//! Who still needs each model asked for through `RequestModel`.
//!
//! Every script's model requests are filed under the same game script (see
//! `script_thread_host`), so the game keeps one request per model for all of them: one
//! resource's `SetModelAsNoLongerNeeded` would drop a model that another resource, or the
//! world props, still waits for or uses. The requests are counted here per requester instead,
//! and the release only reaches the game when nobody else still needs the model. A stopping
//! resource stops needing its models (they stay loaded until the game frees them).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use americasm_script_lua::NativeArg;

/// `RequestModel`: takes the model key.
pub const REQUEST_MODEL: u64 = 0x9DB9_03CF_05D7_01C5;
/// `SetModelAsNoLongerNeeded`: takes the model key.
pub const MODEL_NOT_NEEDED: u64 = 0xD742_B065_B526_9106;
/// The requester name of the world props (`world_props`), which never let a model go.
pub const WORLD_PROPS: &str = "<world props>";

/// The requesters of each model key.
#[derive(Debug, Default)]
pub struct ModelRefs(HashMap<i64, HashSet<Arc<str>>>);

impl ModelRefs {
    pub fn request(&mut self, model: i64, who: Arc<str>) {
        self.0.entry(model).or_default().insert(who);
    }

    /// `who` lets `model` go: whether the game should be told (nobody else needs it).
    pub fn release(&mut self, model: i64, who: &str) -> bool {
        let Some(set) = self.0.get_mut(&model) else {
            return true;
        };
        set.remove(who);
        if set.is_empty() {
            self.0.remove(&model);
            true
        } else {
            false
        }
    }

    /// `who` stopped: it needs none of its models any more.
    pub fn drop_requester(&mut self, who: &str) {
        self.0.retain(|_, set| {
            set.remove(who);
            !set.is_empty()
        });
    }

    pub fn needed_by(&self, model: i64) -> usize {
        self.0.get(&model).map_or(0, HashSet::len)
    }
}

static REFS: Mutex<Option<ModelRefs>> = Mutex::new(None);

fn with_refs<R>(f: impl FnOnce(&mut ModelRefs) -> R) -> R {
    let mut g = REFS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    f(g.get_or_insert_with(ModelRefs::default))
}

fn model_arg(args: &[NativeArg]) -> Option<i64> {
    match args.first() {
        Some(NativeArg::Int(k)) => Some(*k),
        _ => None,
    }
}

/// Before a script's call to `hash`: notes a model request, and decides whether a release goes
/// on to the game (`false`: someone else still needs the model, skip the call).
pub fn before_call(hash: u64, args: &[NativeArg], who: Option<Arc<str>>) -> bool {
    // Calls from the host itself (the world props) are noted through `world_props_need`.
    let (Some(model), Some(who)) = (model_arg(args), who) else {
        return true;
    };
    match hash {
        REQUEST_MODEL => {
            with_refs(|r| r.request(model, who));
            true
        }
        MODEL_NOT_NEEDED => with_refs(|r| r.release(model, &who)),
        _ => true,
    }
}

/// The world props asked for `model`.
pub fn world_props_need(model: i64) {
    with_refs(|r| r.request(model, Arc::from(WORLD_PROPS)));
}

/// A stopping resource no longer needs its models.
pub fn resource_stopped(resource: &str) {
    with_refs(|r| r.drop_requester(resource));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_is_released_only_when_its_last_requester_lets_it_go() {
        let mut r = ModelRefs::default();
        r.request(7, Arc::from("a"));
        r.request(7, Arc::from("b"));
        r.request(7, Arc::from(WORLD_PROPS));
        assert!(!r.release(7, "a"));
        assert!(!r.release(7, "b"));
        assert_eq!(r.needed_by(7), 1);
        // Nobody asked through us: pass the release on as the script meant it.
        assert!(r.release(8, "a"));
        r.request(9, Arc::from("a"));
        assert!(r.release(9, "a"));
        assert_eq!(r.needed_by(9), 0);
    }

    #[test]
    fn a_stopped_resource_needs_nothing() {
        let mut r = ModelRefs::default();
        r.request(7, Arc::from("a"));
        r.request(7, Arc::from("b"));
        r.drop_requester("b");
        assert!(r.release(7, "a"));
    }

    #[test]
    fn asking_twice_needs_one_release() {
        let mut r = ModelRefs::default();
        r.request(7, Arc::from("a"));
        r.request(7, Arc::from("a"));
        assert!(r.release(7, "a"));
    }
}
