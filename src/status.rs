//! A read-only snapshot for an app's sync screen.
use std::collections::BTreeMap;

use crate::Device;
use crate::Network;
use crate::Policy;

/// What an app can show about its sync, from [`App::status`](crate::App::status).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    /// The overall state.
    pub state: State,
    /// Known devices, sorted by ID.
    pub peers: Vec<PeerStatus>,
}

/// The overall sync state. When several apply, the first in this list wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum State {
    /// The app's policy has sync turned off.
    Off,
    /// The policy is pinned to a different tailnet than the current one.
    /// Never repin automatically; ask the user.
    TailnetChanged,
    /// The policy is not pinned yet; the app pins it on first use.
    NotPinned,
    /// No network was given because discovery failed.
    TailscaleUnavailable,
    /// Sync is eligible. Whether the app is listening or syncing right now
    /// is the app's own state.
    Ready,
}

/// One device in a [`Status`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeerStatus {
    /// The stable device ID.
    pub id: String,
    /// The current name, else the last one the policy remembers. Display
    /// only.
    pub name: Option<String>,
    /// The device as discovered (address, online), or `None` if it is not
    /// an eligible peer in the network given.
    pub device: Option<Device>,
    /// Excluded by the policy.
    pub excluded: bool,
    /// The last sync both ends committed, in Unix seconds.
    pub last_sync: Option<u64>,
}

pub(crate) fn snapshot(policy: &Policy, net: Option<&Network>) -> Status {
    let changed = matches!((&policy.tailnet, net), (Some(pinned), Some(n)) if *pinned != n.tailnet);
    let state = if !policy.enabled {
        State::Off
    } else if changed {
        State::TailnetChanged
    } else if policy.tailnet.is_none() {
        State::NotPinned
    } else if net.is_none() {
        State::TailscaleUnavailable
    } else {
        State::Ready
    };
    // Devices from another tailnet must never appear next to this one's
    // receipts as though they were eligible.
    let net = net.filter(|_| !changed);
    let mut peers: BTreeMap<&str, PeerStatus> = BTreeMap::new();
    for device in net.into_iter().flat_map(|n| &n.peers) {
        peers.insert(&device.id, entry(policy, &device.id, Some(device)));
    }
    let me = net.map(|n| n.me.id.as_str());
    for id in policy.excluded.iter().chain(policy.last_sync.keys()) {
        if Some(id.as_str()) != me && !peers.contains_key(id.as_str()) {
            peers.insert(id, entry(policy, id, None));
        }
    }
    Status {
        state,
        peers: peers.into_values().collect(),
    }
}

fn entry(policy: &Policy, id: &str, device: Option<&Device>) -> PeerStatus {
    PeerStatus {
        id: id.to_owned(),
        name: device
            .map(|d| d.name.clone())
            .or_else(|| policy.names.get(id).cloned()),
        device: device.cloned(),
        excluded: policy.excluded.contains(id),
        last_sync: policy.last_sync.get(id).copied(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(tailnet: &str) -> Network {
        let device = |id: &str, last: u8| {
            Device::new(id, format!("{id}-name"), [100, 64, 0, last].into(), true)
        };
        Network::new(
            device("me", 1),
            vec![device("b", 2), device("c", 3)],
            tailnet,
        )
    }

    fn pinned() -> Policy {
        let mut policy = Policy::default();
        policy.pin("home").unwrap();
        policy
    }

    #[test]
    fn states_follow_their_order() {
        let mut policy = Policy::default();
        assert_eq!(
            snapshot(&policy, Some(&net("home"))).state,
            State::NotPinned
        );
        assert_eq!(snapshot(&policy, None).state, State::NotPinned);
        policy.pin("home").unwrap();
        assert_eq!(snapshot(&policy, Some(&net("home"))).state, State::Ready);
        assert_eq!(snapshot(&policy, None).state, State::TailscaleUnavailable);
        assert_eq!(
            snapshot(&policy, Some(&net("work"))).state,
            State::TailnetChanged
        );
        policy.enabled = false;
        assert_eq!(snapshot(&policy, Some(&net("work"))).state, State::Off);
        assert_eq!(snapshot(&policy, None).state, State::Off);
    }

    #[test]
    fn peers_merge_the_network_with_remembered_devices() {
        let mut policy = pinned();
        let gone = Device::new("gone", "old-laptop", [100, 64, 0, 9].into(), false);
        policy.exclude(&gone);
        policy.record_sync(&net("home").peers[0], 50);
        policy.last_sync.insert("me".into(), 1);
        let status = snapshot(&policy, Some(&net("home")));
        let ids: Vec<_> = status.peers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["b", "c", "gone"]);
        assert_eq!(status.peers[0].last_sync, Some(50));
        assert_eq!(status.peers[0].name.as_deref(), Some("b-name"));
        assert!(status.peers[0].device.is_some());
        assert!(status.peers[2].excluded);
        assert!(status.peers[2].device.is_none());
        assert_eq!(status.peers[2].name.as_deref(), Some("old-laptop"));
        // Without a network, receipts and exclusions stay visible.
        let status = snapshot(&policy, None);
        let ids: Vec<_> = status.peers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["b", "gone", "me"]);
        assert_eq!(status.peers[0].name.as_deref(), Some("b-name"));
    }

    #[test]
    fn another_tailnet_never_looks_eligible() {
        let mut policy = pinned();
        policy.record_sync(&net("home").peers[0], 50);
        let status = snapshot(&policy, Some(&net("work")));
        assert_eq!(status.state, State::TailnetChanged);
        assert_eq!(status.peers.len(), 1);
        assert_eq!(status.peers[0].id, "b");
        assert!(status.peers[0].device.is_none());
    }
}
