//! Session-only launcher state for one selected managed server.
use super::{HWND, Id, Page, PostMessageW, State, TextBox, ToastKind, WM_APP_STORE, mpsc};
use americasm_installer::server_host::{
    HostedServer,
    resources::{Inventory, Job, Listing, Receipt},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Change {
    Install,
    Update,
    Remove,
}

#[derive(Default)]
pub(super) struct Session {
    pub host: Option<HostedServer>,
    pub token: TextBox,
    pub inventory: Option<Inventory>,
    pub revision: u64,
    pending: Option<mpsc::Receiver<Result<Receipt, String>>>,
}

impl Session {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn disconnect(&mut self) {
        // A click already submitted can finish, but its result cannot authenticate another Host.
        self.revision = self.revision.wrapping_add(1);
        self.host = None;
        self.inventory = None;
        self.token = TextBox::default();
    }

    pub fn accepts_input(&self) -> bool {
        self.host.is_some() && self.inventory.is_none() && !self.busy()
    }

    fn job(&self, revision: u64, listing: Listing, change: Change) -> Option<Job> {
        if self.revision != revision || self.busy() {
            return None;
        }
        let repo = listing.item.repo.as_deref()?;
        let installed = self
            .inventory
            .as_ref()?
            .lookup(listing.item.id, repo)
            .ok()?;
        match (change, installed) {
            (Change::Install, None) => Some(Job::Install(listing)),
            (Change::Update, Some(p)) => Some(Job::Update(listing, p.clone())),
            (Change::Remove, Some(p)) => Some(Job::Remove(p.clone())),
            _ => None,
        }
    }
}

pub(super) fn mask(input: &TextBox) -> TextBox {
    TextBox {
        text: "•".repeat(input.text.chars().count()),
        anchor: input.anchor,
        caret: input.caret,
        scroll: input.scroll,
    }
}

impl State {
    pub(super) fn select_host(&mut self, host: HostedServer) {
        if self.resources.busy() {
            self.toast(
                "Wait for the current Host request to finish.",
                ToastKind::Info,
            );
            return;
        }
        self.resources.disconnect();
        self.resources.host = Some(host);
        self.go(Page::Store);
        self.scroll.insert(Page::Store, (0.0, 0.0));
        self.focus = Some(Id::StoreToken);
        self.start_caret();
    }

    pub(super) fn change_resource(&mut self, revision: u64, id: u64, change: Change) {
        let Some(Ok(page)) = &self.store_catalog else {
            return;
        };
        let Some(item) = page.items.iter().find(|i| i.id == id) else {
            return;
        };
        let listing = Listing {
            item: item.clone(),
            page: page.page,
            category: self.store_category,
        };
        if let Some(job) = self.resources.job(revision, listing, change) {
            self.start_resource_job(job);
        }
    }

    pub(super) fn start_resource_job(&mut self, job: Job) {
        if self.page != Page::Store || self.resources.busy() {
            return;
        }
        let Some(host) = self.resources.host.clone() else {
            return;
        };
        let token = self.resources.token.text.clone();
        let (tx, rx) = mpsc::channel();
        let hwnd = self.hwnd as usize;
        self.focus = None;
        self.resources.revision = self.resources.revision.wrapping_add(1);
        match std::thread::Builder::new()
            .name("host-resources".into())
            .spawn(move || {
                if tx.send(host.run(&token, job)).is_ok() {
                    unsafe { PostMessageW(hwnd as HWND, WM_APP_STORE, 0, 0) };
                }
            }) {
            Ok(_) => self.resources.pending = Some(rx),
            Err(_) => self.toast("Couldn't start the Host request.", ToastKind::Error),
        }
        self.invalidate();
    }

    pub(super) fn apply_resource_job(&mut self) {
        let Some(rx) = &self.resources.pending else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Host request interrupted. Check the scripts panel.".into())
            }
        };
        self.resources.pending = None;
        match result {
            Ok(receipt) => {
                if self.resources.host.is_some() {
                    self.resources.inventory = Some(receipt.inventory);
                }
                self.toast(receipt.message, ToastKind::Success);
            }
            Err(message) => {
                self.toast(message, ToastKind::Error);
            }
        }
        self.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_is_editable_but_only_the_mask_reaches_text_layout() {
        assert!(Id::StoreToken.is_input());
        let mut token = TextBox::new("example");
        token.anchor = 2;
        token.scroll = 1.5;
        let masked = mask(&token);
        assert_eq!(masked.text, "•".repeat(7));
        assert_eq!((masked.anchor, masked.caret, masked.scroll), (2, 7, 1.5));
        assert_eq!(token.text, "example");
    }

    #[test]
    fn only_a_current_idle_listing_can_queue_the_matching_operation() {
        use americasm_installer::hub::community_store::{Category, parse_catalog};
        use serde_json::json;
        let listing = || {
            let mut page=parse_catalog(br#"{"scripts":[{"id":42,"title":"Shop","category":"scripts","summary":"Shop example","repo":"team/shop","author":{"name":"Team"},"comment_count":0}],"total":1,"page":1,"pages":1}"#).unwrap();
            Listing {
                item: page.items.remove(0),
                category: Category::All,
                page: 1,
            }
        };
        let mut session = Session::default();
        assert!(session.job(0, listing(), Change::Install).is_none());
        session.inventory = Some(Inventory::parse(&json!({"packages":{}})).unwrap());
        assert!(matches!(
            session.job(0, listing(), Change::Install),
            Some(Job::Install(_))
        ));
        assert!(session.job(0, listing(), Change::Remove).is_none());
        assert!(session.job(1, listing(), Change::Install).is_none());
        session.inventory=Some(Inventory::parse(&json!({"packages":{"shop":{
          "version":"1","dependencies":[],"store":{"id":42,"repo":"team/shop","sha":"a".repeat(40)}
        }}})).unwrap());
        assert!(session.job(0, listing(), Change::Install).is_none());
        assert!(
            matches!(session.job(0,listing(),Change::Remove),Some(Job::Remove(p)) if p.name=="shop")
        );
        assert!(
            matches!(session.job(0,listing(),Change::Update),Some(Job::Update(_,p)) if p.name=="shop")
        );
        session.pending = Some(mpsc::channel().1);
        assert!(session.job(0, listing(), Change::Update).is_none());
    }

    #[test]
    fn sign_out_retires_old_action_ids_and_drops_the_token() {
        let mut session = Session::default();
        session.token.set("example");
        let revision = session.revision;
        session.disconnect();
        assert_ne!(session.revision, revision);
        assert!(session.token.text.is_empty());
        assert!(session.host.is_none() && session.inventory.is_none());
    }
}
