//! Centralized deterministic resource ownership ledger (`ResourceOwnershipRegistry`).
//!
//! Every side-effecting handle created by a resource (command, keybind, blip, 3D marker,
//! world text, world prop, ephemeral vehicle, NUI frame/callback/focus lease, RPC callback,
//! state-bag watcher, ephemeral ACE rule, or VFS mount) is recorded under a monotonic
//! [`OwnedHandle`] so stopping, restarting, or quarantining a resource guarantees **zero leaks**.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use americasm_proto::NetEntityId;

/// Monotonic generational handle uniquely identifying one resource-owned host object.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct OwnedHandle(pub u64);

/// Category and identifier of a resource-owned host object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OwnedKind {
    Command(String),
    KeyMapping { command: String, key: String },
    Blip(u32),
    WorldMarker(u32),
    WorldText(u32),
    WorldProp(NetEntityId),
    ServerPed(NetEntityId),
    EphemeralVehicle(NetEntityId),
    NuiFrame(String),
    NuiCallback(String),
    NuiFocusLease,
    ServerCallback(String),
    StateBagWatcher(u64),
    EphemeralAce { principal: String, object: String },
    EphemeralPrincipal { child: String, parent: String },
    VfsMount(String),
}

/// Deterministic report returned by [`ResourceOwnershipRegistry::dispose_resource`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DisposalReport {
    pub resource: String,
    pub disposed: Vec<(OwnedHandle, OwnedKind)>,
    pub released_nui_focus: bool,
}

impl DisposalReport {
    pub fn total_disposed(&self) -> usize {
        self.disposed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.disposed.is_empty() && !self.released_nui_focus
    }
}

/// Central handle ledger tracking every live host object per resource.
#[derive(Clone, Debug)]
pub struct ResourceOwnershipRegistry {
    next_id: u64,
    entries: BTreeMap<OwnedHandle, (Arc<str>, OwnedKind)>,
    by_resource: HashMap<Arc<str>, Vec<OwnedHandle>>,
    nui_focus_owner: Option<Arc<str>>,
}

impl Default for ResourceOwnershipRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceOwnershipRegistry {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            entries: BTreeMap::new(),
            by_resource: HashMap::new(),
            nui_focus_owner: None,
        }
    }

    /// Registers a new object owned by `resource` and returns its unique monotonic [`OwnedHandle`].
    pub fn register(&mut self, resource: &str, kind: OwnedKind) -> OwnedHandle {
        let handle = OwnedHandle(self.next_id);
        self.next_id = self.next_id.saturating_add(1).max(1);
        let owner: Arc<str> = Arc::from(resource);
        if matches!(kind, OwnedKind::NuiFocusLease) {
            self.nui_focus_owner = Some(Arc::clone(&owner));
        }
        self.entries.insert(handle, (Arc::clone(&owner), kind));
        self.by_resource.entry(owner).or_default().push(handle);
        handle
    }

    /// Acquires the exclusive NUI focus lease for `resource`, revoking any previous focus lease
    /// held by another or the same resource so only one owner holds focus at a time.
    pub fn acquire_nui_focus(&mut self, resource: &str) -> OwnedHandle {
        if let Some(prev_owner) = self.nui_focus_owner.clone() {
            let _ = self.remove_matching(&prev_owner, |k| matches!(k, OwnedKind::NuiFocusLease));
        }
        self.register(resource, OwnedKind::NuiFocusLease)
    }

    /// Explicitly releases the NUI focus lease if currently held by `resource`.
    pub fn release_nui_focus(&mut self, resource: &str) -> bool {
        let removed = self.remove_matching(resource, |k| matches!(k, OwnedKind::NuiFocusLease));
        if self
            .nui_focus_owner
            .as_deref()
            .is_some_and(|owner| owner == resource)
        {
            self.nui_focus_owner = None;
            return true;
        }
        !removed.is_empty()
    }

    /// Returns the name of the resource currently holding the NUI focus lease, if any.
    pub fn nui_focus_owner(&self) -> Option<&str> {
        self.nui_focus_owner.as_deref()
    }

    /// Unregisters a single handle owned by `resource` (refuses cross-resource tampering).
    pub fn unregister(&mut self, resource: &str, handle: OwnedHandle) -> Option<OwnedKind> {
        let owned = self
            .entries
            .get(&handle)
            .is_some_and(|(owner, _)| owner.as_ref() == resource);
        if !owned {
            return None;
        }
        let (owner, kind) = self.entries.remove(&handle)?;
        if let Some(list) = self.by_resource.get_mut(&owner) {
            list.retain(|&h| h != handle);
            if list.is_empty() {
                self.by_resource.remove(&owner);
            }
        }
        if matches!(kind, OwnedKind::NuiFocusLease)
            && self
                .nui_focus_owner
                .as_deref()
                .is_some_and(|o| o == resource)
        {
            self.nui_focus_owner = None;
        }
        Some(kind)
    }

    /// Removes all handles owned by `resource` matching `pred` and returns them in registration order.
    pub fn remove_matching(
        &mut self,
        resource: &str,
        pred: impl Fn(&OwnedKind) -> bool,
    ) -> Vec<(OwnedHandle, OwnedKind)> {
        let owner_key: Arc<str> = Arc::from(resource);
        let Some(handles) = self.by_resource.get_mut(&owner_key) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(handles.len());
        for &h in handles.iter() {
            if let Some((_, kind)) = self.entries.get(&h)
                && pred(kind)
            {
                if let Some((_, owned_kind)) = self.entries.remove(&h) {
                    if matches!(owned_kind, OwnedKind::NuiFocusLease)
                        && self
                            .nui_focus_owner
                            .as_deref()
                            .is_some_and(|o| o == resource)
                    {
                        self.nui_focus_owner = None;
                    }
                    removed.push((h, owned_kind));
                }
            } else {
                kept.push(h);
            }
        }
        if kept.is_empty() {
            self.by_resource.remove(&owner_key);
        } else {
            *handles = kept;
        }
        removed
    }

    /// Atomically and deterministically disposes EVERY handle owned by `resource`.
    ///
    /// If `resource` held the NUI focus lease, immediately clears `nui_focus_owner` and sets
    /// `report.released_nui_focus = true` so a crashing/stopped resource can never trap input.
    pub fn dispose_resource(&mut self, resource: &str) -> DisposalReport {
        let owner_key: Arc<str> = Arc::from(resource);
        let mut disposed = Vec::new();
        let mut released_nui_focus = false;

        if let Some(handles) = self.by_resource.remove(&owner_key) {
            disposed.reserve(handles.len());
            for h in handles {
                if let Some((_, kind)) = self.entries.remove(&h) {
                    if matches!(kind, OwnedKind::NuiFocusLease) {
                        released_nui_focus = true;
                    }
                    disposed.push((h, kind));
                }
            }
        }
        if self
            .nui_focus_owner
            .as_deref()
            .is_some_and(|o| o == resource)
        {
            self.nui_focus_owner = None;
            released_nui_focus = true;
        }

        DisposalReport {
            resource: resource.to_owned(),
            disposed,
            released_nui_focus,
        }
    }

    /// Returns all active handles owned by `resource`.
    pub fn handles_for(&self, resource: &str) -> Vec<(OwnedHandle, OwnedKind)> {
        let owner_key: Arc<str> = Arc::from(resource);
        let Some(handles) = self.by_resource.get(&owner_key) else {
            return Vec::new();
        };
        handles
            .iter()
            .filter_map(|h| self.entries.get(h).map(|(_, kind)| (*h, kind.clone())))
            .collect()
    }

    /// Returns the number of active handles owned by `resource`.
    pub fn count_for(&self, resource: &str) -> usize {
        let owner_key: Arc<str> = Arc::from(resource);
        self.by_resource.get(&owner_key).map_or(0, Vec::len)
    }

    /// Returns total active handles across all resources.
    pub fn total_handles(&self) -> usize {
        self.entries.len()
    }
}
