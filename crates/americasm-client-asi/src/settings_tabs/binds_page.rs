//! The Key Binds tab: the key binds registry (`keybinds.json`: the built-in actions and the
//! resources' `RegisterKeyMapping`) on the game's settings screen, a row per action naming its
//! key ("Push-to-talk: N"), a section for the built-in actions and one per resource.
//!
//! Enter on a row, then a key, binds that key (Esc keeps the key); the bind is saved and used at
//! once, as `F8 bind <action> <key>` does. A key the registry refuses (reserved, or bound to
//! another action) leaves the bind as it was, with a log line.

use super::keys::{self, Captured};
use super::pages::{self, Kind, Page, Row, Section};
use super::words::{self, Words};
use crate::keybinds::KeyMapping;

pub const PAGE: &str = "binds";
/// Row id for the "Restore Defaults" action button on the Key Binds tab.
pub const RESTORE_DEFAULTS_ROW: &str = "restore_defaults";
/// The resource of the built-in actions.
const CORE: &str = "core";
/// The one section the resources' binds share while their names are hidden.
const SERVER: &str = "\u{0}server";

static HIDE_RESOURCES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `SetKeyMappingHideResources(hide)`: list every resource's binds under one "Server" section
/// instead of a section named after each resource (the server's own choice; off by default and
/// at each new session).
pub fn set_hide_resources(hide: bool) {
    HIDE_RESOURCES.store(hide, std::sync::atomic::Ordering::Relaxed);
}

/// The section a bind of `resource` goes in.
fn section_of(resource: &str, hide: bool) -> &str {
    if hide && resource != CORE {
        SERVER
    } else {
        resource
    }
}

fn owner_label<'a>(resource: &'a str, w: &'a Words, hide: bool) -> &'a str {
    if resource == CORE {
        w.get("binds.section.core")
    } else if hide {
        w.get("binds.section.server")
    } else {
        resource
    }
}

fn row_description(b: &KeyMapping, binds: &[KeyMapping], w: &Words, hide: bool) -> String {
    let owner = owner_label(&b.resource, w, hide);
    let mut desc = if b.resource == CORE {
        format!("{} Owner: {owner}.", w.get("binds.row_about"))
    } else {
        format!(
            "{} Owner: {owner}.",
            w.get("binds.server_about").replace("{command}", &b.action)
        )
    };
    let conflicts: Vec<String> = binds
        .iter()
        .filter(|other| other.action != b.action && other.vk_code == b.vk_code)
        .map(|other| {
            format!(
                "{} ({})",
                other.action,
                owner_label(&other.resource, w, hide)
            )
        })
        .collect();
    if !conflicts.is_empty() {
        desc.push_str(&format!(" Conflict with {}.", conflicts.join(", ")));
    }
    desc
}

/// The binds page: the built-in actions, then a section per resource (in name order).
pub fn page(binds: &[KeyMapping], w: &Words) -> Page {
    page_with(
        binds,
        w,
        HIDE_RESOURCES.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// [`page`], with the resources' names hidden when `hide` is set.
fn page_with(binds: &[KeyMapping], w: &Words, hide: bool) -> Page {
    let mut resources: Vec<&str> = binds
        .iter()
        .map(|b| section_of(&b.resource, hide))
        .collect();
    resources.sort_unstable_by_key(|r| (*r != CORE, *r));
    resources.dedup();
    let sections = resources
        .into_iter()
        .map(|res| {
            let mut rows: Vec<Row> = binds
                .iter()
                .filter(|b| section_of(&b.resource, hide) == res)
                .map(|b| Row {
                    id: b.action.clone(),
                    label: if b.description.trim().is_empty() {
                        b.action.clone()
                    } else {
                        b.description.clone()
                    },
                    description: row_description(b, binds, w, hide),
                    kind: Kind::Text(b.bound_key.clone()),
                    value: 0,
                })
                .collect();
            if res == CORE {
                rows.push(Row {
                    id: RESTORE_DEFAULTS_ROW.to_owned(),
                    label: "Restore Default Key Binds".to_owned(),
                    description: "Reset all built-in and resource binds back to their defaults."
                        .to_owned(),
                    kind: Kind::Button,
                    value: 0,
                });
            }
            Section {
                title: owner_label(res, w, hide).to_owned(),
                rows,
            }
        })
        .collect();
    Page {
        id: PAGE.into(),
        label: w.get("binds.tab").into(),
        on: None,
        sections,
    }
}

/// Restores every modified binding in `binds` back to its `default_key` using `rebind`, parking
/// swap-cycle occupants on a temporary unused key first so swapped defaults never deadlock.
pub fn restore_all_defaults<F>(binds: &[KeyMapping], mut rebind: F) -> usize
where
    F: FnMut(&str, &str) -> Result<KeyMapping, String>,
{
    let mut current: Vec<KeyMapping> = binds.to_vec();
    let mut changed = 0usize;

    // Candidate scratch keys to break swap cycles (e.g. A<->B) without colliding with live binds.
    let free_scratch_key = |state: &[KeyMapping]| -> Option<String> {
        (0x03..=0xFE_u32).find_map(|vk| {
            let name = crate::keybinds::key_name_for_vk(vk)?;
            (!state.iter().any(|m| m.vk_code == vk)).then_some(name)
        })
    };

    for idx in 0..current.len() {
        let action = current[idx].action.clone();
        let default_key = current[idx].default_key.clone();
        let Ok((canon_default, default_vk)) = crate::keybinds::parse_bindable_key(&default_key)
        else {
            continue;
        };
        if current[idx].vk_code == default_vk && current[idx].bound_key == canon_default {
            continue;
        }
        // If another modified action currently occupies `default_vk`, park it on a scratch key.
        if let Some(occ_idx) = current
            .iter()
            .position(|m| m.action != action && m.vk_code == default_vk)
        {
            let occ_action = current[occ_idx].action.clone();
            if let Some(scratch) = free_scratch_key(&current)
                && let Ok(parked) = rebind(&occ_action, &scratch)
            {
                current[occ_idx] = parked;
            }
        }
        if let Ok(restored) = rebind(&action, &canon_default) {
            current[idx] = restored;
            changed += 1;
        }
    }
    changed
}

/// The text on the right of each row of `p`.
fn texts(p: &Page) -> Vec<(String, String)> {
    p.sections
        .iter()
        .flat_map(|s| &s.rows)
        .filter_map(|r| match &r.kind {
            Kind::Text(t) => Some((r.id.clone(), t.clone())),
            _ => None,
        })
        .collect()
}

/// The page's rows and words without the keys: when these change, the page is built again; keys
/// alone change in place.
fn shape(p: &Page) -> Vec<String> {
    let mut v = vec![p.label.clone()];
    for s in &p.sections {
        v.push(s.title.clone());
        for r in &s.rows {
            v.extend([r.id.clone(), r.label.clone(), r.description.clone()]);
        }
    }
    v
}

/// Binds the virtual key `vk` to `action`.
fn bind(action: &str, vk: u32) {
    let Some(name) = crate::keybinds::key_name_for_vk(vk) else {
        return;
    };
    match crate::runtime::rebind_key(action, &name) {
        Ok(m) => crate::diag_log::log(
            "settings_tabs_binds",
            &format!("{} = {}", m.action, m.bound_key),
        ),
        Err(e) => crate::diag_log::log(
            "settings_tabs_binds",
            &format!("{action} not bound to {name}: {e}"),
        ),
    }
}

/// Keeps the binds rows, for ever (its own thread): shows the keys, and binds a key when the
/// player picks a row and presses one.
pub fn run() {
    let mut waiting: Option<String> = None;
    let mut built: Option<Vec<String>> = None;
    let mut shown: Vec<(String, String)> = Vec::new();
    let mut accepts = keys::accepts();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(25));
        let now = keys::accepts();
        let picked = now != accepts;
        accepts = now;
        let on = super::focused().filter(|(p, _)| p == PAGE).map(|(_, r)| r);
        match &waiting {
            None => {
                if picked && let Some(a) = on {
                    if a == RESTORE_DEFAULTS_ROW {
                        if let Some(binds) = crate::runtime::keybind_list() {
                            let n = restore_all_defaults(&binds, crate::runtime::rebind_key);
                            crate::diag_log::log(
                                "settings_tabs_binds",
                                &format!("restored defaults ({n} binds changed)"),
                            );
                        }
                    } else {
                        super::trace("settings_tabs_binds", &format!("waiting for a key: {a}"));
                        keys::capture_start();
                        waiting = Some(a);
                    }
                }
            }
            Some(a) => {
                if let Some(got) = keys::capture_take() {
                    if let Captured::Key(vk) = got {
                        bind(a, vk);
                    }
                    waiting = None;
                } else if on.as_deref() != Some(a.as_str()) {
                    // Left the row or the screen: nothing bound.
                    keys::capture_stop();
                    waiting = None;
                }
            }
        }
        let Some(binds) = crate::runtime::keybind_list() else {
            continue;
        };
        let w = words::for_language(super::language());
        let p = page(&binds, &w);
        let mut want = texts(&p);
        if let Some(a) = &waiting {
            for (id, t) in &mut want {
                if id == a {
                    *t = w.get("binds.press").into();
                }
            }
        }
        let s = shape(&p);
        if built.as_ref() != Some(&s) {
            super::retext(&p);
            pages::set_page(p);
            if built.is_some() {
                crate::diag_log::log(
                    "settings_tabs_binds",
                    "rows changed: shown the next time the tab opens",
                );
            }
            built = Some(s);
            shown.clone_from(&want);
        }
        for (id, t) in &want {
            if !shown.iter().any(|(i, s)| i == id && s == t) {
                super::show_text(PAGE, id, t);
            }
        }
        shown = want;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keybinds::KeybindRegistry;
    use std::collections::HashMap;

    #[test]
    fn the_built_in_actions_come_first_then_each_resource() {
        let mut reg = KeybindRegistry::new();
        reg.register_key_mapping("police", "open_mdt", "Open police MDT", "F7")
            .unwrap();
        reg.register_key_mapping("emotes", "handsup", "", "X")
            .unwrap();
        let p = page(&reg.list(), &Words::new(HashMap::new()));
        let titles: Vec<&str> = p.sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["AmericasM", "emotes", "police"]);
        assert_eq!(p.label, "Key Binds");
        let row = |id: &str| {
            p.sections
                .iter()
                .flat_map(|s| &s.rows)
                .find(|r| r.id == id)
                .unwrap()
        };
        assert_eq!(row("voice_ptt").kind, Kind::Text("N".into()));
        assert_eq!(row("voice_ptt").label, "Proximity Voice Push-to-Talk");
        assert_eq!(row("open_mdt").kind, Kind::Text("F7".into()));
        assert!(row("open_mdt").description.contains("open_mdt"));
        // No description: the action names the row.
        assert_eq!(row("handsup").label, "handsup");
    }

    #[test]
    fn hidden_resource_names_put_every_resource_bind_in_one_section() {
        let mut reg = KeybindRegistry::new();
        reg.register_key_mapping("police", "open_mdt", "Open police MDT", "F7")
            .unwrap();
        reg.register_key_mapping("emotes", "handsup", "", "X")
            .unwrap();
        let w = Words::new(HashMap::new());
        let p = page_with(&reg.list(), &w, true);
        let titles: Vec<&str> = p.sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["AmericasM", "Server"]);
        let rows: Vec<&str> = p.sections[1].rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&"open_mdt") && rows.contains(&"handsup"));
        let text = format!("{p:?}");
        assert!(
            !text.contains("Owner: police") && !text.contains("Owner: emotes"),
            "{text}"
        );
        assert!(text.contains("Owner: Server."), "{text}");
    }

    #[test]
    fn a_new_key_changes_the_row_in_place() {
        let mut reg = KeybindRegistry::new();
        let w = Words::new(HashMap::new());
        let a = page(&reg.list(), &w);
        reg.rebind("voice_ptt", "V").unwrap();
        let b = page(&reg.list(), &w);
        assert_eq!(shape(&a), shape(&b));
        assert_ne!(texts(&a), texts(&b));
        reg.register_key_mapping("jobs", "jobmenu", "Job menu", "F9")
            .unwrap();
        assert_ne!(shape(&b), shape(&page(&reg.list(), &w)));
    }

    #[test]
    fn u14_binds_page_surfaces_conflicts_owners_and_restore_defaults() {
        let mut reg = KeybindRegistry::new();
        reg.register_key_mapping("job-menu", "open_job_menu", "Job menu", "F6")
            .unwrap();
        let p = page(&reg.list(), &Words::new(HashMap::new()));
        let row = |id: &str| {
            p.sections
                .iter()
                .flat_map(|s| &s.rows)
                .find(|r| r.id == id)
                .unwrap_or_else(|| panic!("missing row {id}"))
        };
        let photo = row("photo_mode");
        let job = row("open_job_menu");
        assert!(
            photo.description.to_ascii_lowercase().contains("conflict")
                && photo.description.contains("open_job_menu"),
            "conflicting built-in row must name conflicting action: {}",
            photo.description
        );
        assert!(
            job.description.to_ascii_lowercase().contains("conflict")
                && job.description.contains("photo_mode"),
            "conflicting resource row must name conflicting action: {}",
            job.description
        );
        assert!(
            job.description.contains("job-menu"),
            "resource row must show its current owner: {}",
            job.description
        );
        assert!(
            p.sections
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| matches!(r.kind, Kind::Button)),
            "binds page must offer a Restore Defaults button row"
        );
    }

    #[test]
    fn u14_restore_all_defaults_breaks_swap_cycles_cleanly() {
        let mut reg = KeybindRegistry::new();
        reg.rebind("chat", "V").unwrap();
        reg.rebind("scoreboard", "T").unwrap();
        reg.rebind("chat", "Z").unwrap();
        let changed = restore_all_defaults(&reg.list(), |a, k| reg.rebind(a, k));
        assert_eq!(changed, 2);
        assert_eq!(reg.vk_for_action("chat"), Some(u32::from(b'T')));
        assert_eq!(reg.vk_for_action("scoreboard"), Some(u32::from(b'Z')));
    }
}
