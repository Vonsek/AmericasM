//! Server-authoritative economy, weight-bounded inventory, and weapon loadout store
//! persisted to `economy.json` keyed by verified Ed25519 `cta:` identity.
//!
//! When `ServerConfig::disable_sp_economy` is `true`, the server enforces weapon ownership
//! on `WeaponFireEvent` (rejecting spoofed shots from unowned weapons!).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Replicated player State Bag key storing compact economy & weapon count summary JSON.
pub const ECONOMY_BAG_KEY: &str = "economy:balance";

/// Default starting cash for newly created player accounts.
pub const DEFAULT_STARTING_CASH: i64 = 500;

/// Default starting bank balance for newly created player accounts.
pub const DEFAULT_STARTING_BANK: i64 = 5_000;

/// Default maximum carry weight per player inventory.
pub const DEFAULT_MAX_INVENTORY_WEIGHT: f32 = 50.0;

/// Hard stack limit per inventory item ID.
pub const MAX_ITEM_STACK: u32 = 999;

/// Hard balance ceiling (prevents integer overflow exploits).
pub const MAX_BALANCE: i64 = 1_000_000_000;

/// Maximum distinct custom accounts per player beyond `"cash"` and `"bank"`.
pub const MAX_CUSTOM_ACCOUNTS: usize = 32;

/// Single stacked inventory item entry.
#[derive(Clone, Debug, PartialEq)]
pub struct InventoryItem {
    pub id: String,
    pub quantity: u32,
    pub unit_weight: f32,
}

/// Persistent economy, inventory, and authorized weapon loadout for one Ed25519 `cta:` ID.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerAccount {
    pub cta_id: String,
    pub cash: i64,
    pub bank: i64,
    pub custom_accounts: BTreeMap<String, i64>,
    pub max_weight: f32,
    pub items: BTreeMap<String, InventoryItem>,
    pub weapons: BTreeSet<u32>,
}

impl PlayerAccount {
    pub fn new(cta_id: String) -> Self {
        Self {
            cta_id,
            cash: DEFAULT_STARTING_CASH,
            bank: DEFAULT_STARTING_BANK,
            custom_accounts: BTreeMap::new(),
            max_weight: DEFAULT_MAX_INVENTORY_WEIGHT,
            items: BTreeMap::new(),
            weapons: BTreeSet::new(),
        }
    }

    pub fn current_weight(&self) -> f32 {
        self.items
            .values()
            .map(|i| i.unit_weight * (i.quantity as f32))
            .sum()
    }

    pub fn to_state_bag_json(&self) -> String {
        format!(
            r#"{{"cash":{},"bank":{},"items":{},"weapons":{}}}"#,
            self.cash,
            self.bank,
            self.items.len(),
            self.weapons.len()
        )
    }
}

/// Errors returned by server-authoritative economy/inventory/loadout operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EconomyError {
    InvalidAmount,
    InsufficientFunds,
    Overflow,
    InvalidItem(String),
    StackLimitExceeded {
        max: u32,
    },
    WeightLimitExceeded,
    SelfTransfer,
    InvalidAccount(String),
    TooManyAccounts {
        max: usize,
    },
    /// The change could not be written to `economy.json`; it was undone.
    Persistence(String),
}

impl std::fmt::Display for EconomyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidAmount => write!(f, "amount must be positive"),
            Self::InsufficientFunds => write!(f, "insufficient funds"),
            Self::Overflow => write!(f, "balance ceiling exceeded"),
            Self::InvalidItem(id) => write!(f, "invalid item '{id}'"),
            Self::StackLimitExceeded { max } => write!(f, "item stack exceeds limit ({max})"),
            Self::WeightLimitExceeded => write!(f, "inventory weight limit exceeded"),
            Self::SelfTransfer => write!(f, "cannot transfer funds to yourself"),
            Self::InvalidAccount(name) => write!(f, "invalid account name '{name}'"),
            Self::TooManyAccounts { max } => write!(f, "custom account limit exceeded ({max})"),
            Self::Persistence(err) => write!(f, "the change could not be saved: {err}"),
        }
    }
}

/// Persistent Ed25519-keyed economy, inventory, and weapon loadout manager.
pub struct EconomyStore {
    accounts: BTreeMap<String, PlayerAccount>,
    path: Option<PathBuf>,
    /// Set when the file at `path` was damaged at load: saving would replace it with a store
    /// that is missing its accounts, so every save fails with this message instead.
    save_blocked: Option<String>,
}

/// Accounts as they were before a mutation (`None`: did not exist), restored if saving fails.
type Undo = Option<Vec<(String, Option<PlayerAccount>)>>;

impl Default for EconomyStore {
    fn default() -> Self {
        Self::new()
    }
}

impl EconomyStore {
    pub fn new() -> Self {
        Self {
            accounts: BTreeMap::new(),
            path: None,
            save_blocked: None,
        }
    }

    /// Loads `economy.json` from `path`. A missing file is a first run (empty store); an
    /// unreadable, truncated or otherwise damaged file is an error, never an empty store.
    pub fn load(path: &Path) -> io::Result<Self> {
        let mut store = Self {
            accounts: BTreeMap::new(),
            path: Some(path.to_path_buf()),
            save_blocked: None,
        };
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(store),
            Err(e) => return Err(e),
        };
        let accounts =
            parse_economy_json(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        for acc in accounts {
            store.accounts.insert(acc.cta_id.clone(), acc);
        }
        Ok(store)
    }

    /// Like [`Self::load`], but a damaged file does not stop the caller: it is copied aside,
    /// logged as an error, and the returned (empty) store refuses every save, so the damaged
    /// file is never overwritten by an empty or partial one (and every change reports
    /// [`EconomyError::Persistence`]). Prefer [`Self::load`] at startup.
    pub fn load_or_empty(path: &Path) -> Self {
        match Self::load(path) {
            Ok(store) => store,
            Err(err) => {
                let copy = crate::character_store::preserve_damaged_file(path);
                let msg = format!(
                    "{} could not be loaded ({err}); saving is disabled so it is not \
                     overwritten (copy kept at {})",
                    path.display(),
                    copy.as_deref()
                        .map_or_else(|| "<copy failed>".to_owned(), |p| p.display().to_string())
                );
                tracing::error!("{msg}");
                Self {
                    accounts: BTreeMap::new(),
                    path: Some(path.to_path_buf()),
                    save_blocked: Some(msg),
                }
            }
        }
    }

    /// Runs a mutation of `keys`' accounts; if it fails, accounts it created on the way (default
    /// accounts made by `entry().or_insert_with` before a check failed) are dropped again, so a
    /// refused call for an unknown id never adds, or later persists, an account.
    fn forget_new_on_err<T>(
        &mut self,
        keys: &[&str],
        f: impl FnOnce(&mut Self) -> Result<T, EconomyError>,
    ) -> Result<T, EconomyError> {
        let fresh: Vec<String> = keys
            .iter()
            .map(|k| normalize_id(k))
            .filter(|k| !self.accounts.contains_key(k))
            .collect();
        let res = f(self);
        if res.is_err() {
            for k in fresh {
                self.accounts.remove(&k);
            }
        }
        res
    }

    /// Sets a balance (see `set_money_inner`); a refused call creates no account.
    pub fn set_money(
        &mut self,
        cta_id: &str,
        account: &str,
        amount: i64,
    ) -> Result<i64, EconomyError> {
        self.forget_new_on_err(&[cta_id], |s| s.set_money_inner(cta_id, account, amount))
    }

    /// Adds to a balance; a refused call creates no account.
    pub fn add_money(
        &mut self,
        cta_id: &str,
        account: &str,
        delta: i64,
    ) -> Result<i64, EconomyError> {
        self.forget_new_on_err(&[cta_id], |s| s.add_money_inner(cta_id, account, delta))
    }

    /// Deducts from a balance; a refused call creates no account.
    pub fn remove_money(
        &mut self,
        cta_id: &str,
        account: &str,
        delta: i64,
    ) -> Result<i64, EconomyError> {
        self.forget_new_on_err(&[cta_id], |s| s.remove_money_inner(cta_id, account, delta))
    }

    /// Transfers between identities; a refused call creates no account.
    pub fn transfer_money(
        &mut self,
        from_cta: &str,
        to_cta: &str,
        account: &str,
        amount: i64,
    ) -> Result<(i64, i64), EconomyError> {
        self.forget_new_on_err(&[from_cta, to_cta], |s| {
            s.transfer_money_inner(from_cta, to_cta, account, amount)
        })
    }

    /// Adds (or removes) cash; a refused call creates no account.
    pub fn give_cash(&mut self, cta_id: &str, delta: i64) -> Result<i64, EconomyError> {
        self.forget_new_on_err(&[cta_id], |s| s.give_cash_inner(cta_id, delta))
    }

    /// Transfers cash; a refused call creates no account.
    pub fn transfer_cash(
        &mut self,
        from_cta: &str,
        to_cta: &str,
        amount: i64,
    ) -> Result<(i64, i64), EconomyError> {
        self.forget_new_on_err(&[from_cta, to_cta], |s| {
            s.transfer_cash_inner(from_cta, to_cta, amount)
        })
    }

    /// Buys an item; a refused call creates no account.
    pub fn purchase_item(
        &mut self,
        cta_id: &str,
        cost: i64,
        item_id: &str,
        qty: u32,
        unit_weight: f32,
    ) -> Result<i64, EconomyError> {
        self.forget_new_on_err(&[cta_id], |s| {
            s.purchase_item_inner(cta_id, cost, item_id, qty, unit_weight)
        })
    }

    /// Remembers `keys`' accounts before a mutation (only when changes are saved to a file).
    fn undo_point(&self, keys: &[&str]) -> Undo {
        self.path.as_ref()?;
        Some(
            keys.iter()
                .map(|k| ((*k).to_owned(), self.accounts.get(*k).cloned()))
                .collect(),
        )
    }

    /// Saves a mutation. If that fails the mutation is undone and reported, so a change is
    /// never acknowledged unless it is on disk.
    fn commit(&mut self, undo: Undo) -> Result<(), EconomyError> {
        let Some(undo) = undo else {
            return Ok(());
        };
        self.save().map_err(|err| {
            for (key, acc) in undo {
                match acc {
                    Some(acc) => {
                        self.accounts.insert(key, acc);
                    }
                    None => {
                        self.accounts.remove(&key);
                    }
                }
            }
            tracing::error!(%err, "economy.json save failed; the change was undone");
            EconomyError::Persistence(err.to_string())
        })
    }

    /// Initializes a store from pre-loaded accounts (e.g. from SQLite WAL) without sync JSON writes.
    pub fn from_accounts(accounts: Vec<PlayerAccount>) -> Self {
        let mut map = BTreeMap::new();
        for acc in accounts {
            map.insert(normalize_id(&acc.cta_id), acc);
        }
        Self {
            accounts: map,
            path: None,
            save_blocked: None,
        }
    }

    /// Iterates over all stored economy accounts.
    pub fn accounts(&self) -> impl Iterator<Item = &PlayerAccount> {
        self.accounts.values()
    }

    /// Disables synchronous `economy.json` writes when off-tick SQLite WAL owns persistence.
    pub fn disable_json_writes(&mut self) {
        self.path = None;
    }

    /// Encodes a weapon hash set to canonical CSV for SQLite storage.
    pub fn encode_weapons_csv(weapons: &BTreeSet<u32>) -> String {
        weapons
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Decodes a canonical weapon CSV from SQLite storage.
    pub fn decode_weapons_csv(csv: &str) -> BTreeSet<u32> {
        csv.split(',')
            .filter_map(|t| t.trim().parse::<u32>().ok())
            .filter(|&h| h != 0)
            .collect()
    }

    /// Encodes an inventory map to canonical `id:qty:weight|...` CSV for SQLite storage.
    pub fn encode_items_csv(items: &BTreeMap<String, InventoryItem>) -> String {
        items
            .values()
            .map(|i| format!("{}:{}:{:.3}", escape_json(&i.id), i.quantity, i.unit_weight))
            .collect::<Vec<_>>()
            .join("|")
    }

    /// Encodes custom accounts (`name:balance|...`) for SQLite WAL & JSON storage.
    pub fn encode_custom_accounts_csv(custom: &BTreeMap<String, i64>) -> String {
        custom
            .iter()
            .map(|(k, v)| format!("{k}:{v}"))
            .collect::<Vec<_>>()
            .join("|")
    }

    /// Decodes custom accounts (`name:balance|...`) from SQLite WAL & JSON storage.
    pub fn decode_custom_accounts_csv(csv: &str) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        for entry in csv.split('|').filter(|t| !t.is_empty()) {
            if let Some((name, bal_str)) = entry.split_once(':')
                && let (Ok(clean), Ok(bal)) = (
                    americasm_scripting::validate_economy_account_name(name),
                    bal_str.parse::<i64>(),
                )
                && clean != "cash"
                && clean != "bank"
                && (0..=MAX_BALANCE).contains(&bal)
                && out.len() < MAX_CUSTOM_ACCOUNTS
            {
                out.insert(clean, bal);
            }
        }
        out
    }

    /// Reads the balance of `"cash"`, `"bank"`, or a custom `^[a-z0-9_]{1,24}$` account.
    pub fn get_money(&self, cta_id: &str, account: &str) -> Result<i64, EconomyError> {
        let acct = americasm_scripting::validate_economy_account_name(account)
            .map_err(|_| EconomyError::InvalidAccount(account.to_owned()))?;
        let key = normalize_id(cta_id);
        let Some(acc) = self.accounts.get(&key) else {
            return Ok(match acct.as_str() {
                "cash" => DEFAULT_STARTING_CASH,
                "bank" => DEFAULT_STARTING_BANK,
                _ => 0,
            });
        };
        Ok(match acct.as_str() {
            "cash" => acc.cash,
            "bank" => acc.bank,
            other => acc.custom_accounts.get(other).copied().unwrap_or(0),
        })
    }

    /// Sets the balance of `"cash"`, `"bank"`, or a custom account to `amount` (`0..=MAX_BALANCE`).
    fn set_money_inner(
        &mut self,
        cta_id: &str,
        account: &str,
        amount: i64,
    ) -> Result<i64, EconomyError> {
        if amount < 0 {
            return Err(EconomyError::InvalidAmount);
        }
        if amount > MAX_BALANCE {
            return Err(EconomyError::Overflow);
        }
        let acct = americasm_scripting::validate_economy_account_name(account)
            .map_err(|_| EconomyError::InvalidAccount(account.to_owned()))?;
        let key = normalize_id(cta_id);
        let undo = self.undo_point(&[&key]);
        let acc = self
            .accounts
            .entry(key.clone())
            .or_insert_with(|| PlayerAccount::new(key));
        match acct.as_str() {
            "cash" => acc.cash = amount,
            "bank" => acc.bank = amount,
            other => {
                if !acc.custom_accounts.contains_key(other)
                    && acc.custom_accounts.len() >= MAX_CUSTOM_ACCOUNTS
                {
                    return Err(EconomyError::TooManyAccounts {
                        max: MAX_CUSTOM_ACCOUNTS,
                    });
                }
                acc.custom_accounts.insert(other.to_owned(), amount);
            }
        }
        self.commit(undo)?;
        Ok(amount)
    }

    /// Adds a non-negative `delta` to `"cash"`, `"bank"`, or a custom account.
    fn add_money_inner(
        &mut self,
        cta_id: &str,
        account: &str,
        delta: i64,
    ) -> Result<i64, EconomyError> {
        if delta < 0 {
            return Err(EconomyError::InvalidAmount);
        }
        let acct = americasm_scripting::validate_economy_account_name(account)
            .map_err(|_| EconomyError::InvalidAccount(account.to_owned()))?;
        let key = normalize_id(cta_id);
        let undo = self.undo_point(&[&key]);
        let acc = self
            .accounts
            .entry(key.clone())
            .or_insert_with(|| PlayerAccount::new(key));
        let cur = match acct.as_str() {
            "cash" => acc.cash,
            "bank" => acc.bank,
            other => acc.custom_accounts.get(other).copied().unwrap_or(0),
        };
        let next = cur.checked_add(delta).ok_or(EconomyError::Overflow)?;
        if next > MAX_BALANCE {
            return Err(EconomyError::Overflow);
        }
        match acct.as_str() {
            "cash" => acc.cash = next,
            "bank" => acc.bank = next,
            other => {
                if !acc.custom_accounts.contains_key(other)
                    && acc.custom_accounts.len() >= MAX_CUSTOM_ACCOUNTS
                {
                    return Err(EconomyError::TooManyAccounts {
                        max: MAX_CUSTOM_ACCOUNTS,
                    });
                }
                acc.custom_accounts.insert(other.to_owned(), next);
            }
        }
        self.commit(undo)?;
        Ok(next)
    }

    /// Deducts a non-negative `delta` from `"cash"`, `"bank"`, or a custom account (no overdraft).
    fn remove_money_inner(
        &mut self,
        cta_id: &str,
        account: &str,
        delta: i64,
    ) -> Result<i64, EconomyError> {
        if delta < 0 {
            return Err(EconomyError::InvalidAmount);
        }
        let acct = americasm_scripting::validate_economy_account_name(account)
            .map_err(|_| EconomyError::InvalidAccount(account.to_owned()))?;
        let key = normalize_id(cta_id);
        let undo = self.undo_point(&[&key]);
        let acc = self
            .accounts
            .entry(key.clone())
            .or_insert_with(|| PlayerAccount::new(key));
        let cur = match acct.as_str() {
            "cash" => acc.cash,
            "bank" => acc.bank,
            other => acc.custom_accounts.get(other).copied().unwrap_or(0),
        };
        if cur < delta {
            return Err(EconomyError::InsufficientFunds);
        }
        let next = cur - delta;
        match acct.as_str() {
            "cash" => acc.cash = next,
            "bank" => acc.bank = next,
            other => {
                if acc.custom_accounts.contains_key(other) || next > 0 {
                    acc.custom_accounts.insert(other.to_owned(), next);
                }
            }
        }
        self.commit(undo)?;
        Ok(next)
    }

    /// Atomically transfers a positive `amount` between two distinct identities on `account`.
    fn transfer_money_inner(
        &mut self,
        from_cta: &str,
        to_cta: &str,
        account: &str,
        amount: i64,
    ) -> Result<(i64, i64), EconomyError> {
        if amount <= 0 {
            return Err(EconomyError::InvalidAmount);
        }
        let acct = americasm_scripting::validate_economy_account_name(account)
            .map_err(|_| EconomyError::InvalidAccount(account.to_owned()))?;
        let from_key = normalize_id(from_cta);
        let to_key = normalize_id(to_cta);
        if from_key == to_key {
            return Err(EconomyError::SelfTransfer);
        }
        let undo = self.undo_point(&[&from_key, &to_key]);

        let from_cur = {
            let acc = self
                .accounts
                .entry(from_key.clone())
                .or_insert_with(|| PlayerAccount::new(from_key.clone()));
            match acct.as_str() {
                "cash" => acc.cash,
                "bank" => acc.bank,
                other => acc.custom_accounts.get(other).copied().unwrap_or(0),
            }
        };
        if from_cur < amount {
            return Err(EconomyError::InsufficientFunds);
        }

        let to_cur = {
            let acc = self
                .accounts
                .entry(to_key.clone())
                .or_insert_with(|| PlayerAccount::new(to_key.clone()));
            match acct.as_str() {
                "cash" => acc.cash,
                "bank" => acc.bank,
                other => {
                    if !acc.custom_accounts.contains_key(other)
                        && acc.custom_accounts.len() >= MAX_CUSTOM_ACCOUNTS
                    {
                        return Err(EconomyError::TooManyAccounts {
                            max: MAX_CUSTOM_ACCOUNTS,
                        });
                    }
                    acc.custom_accounts.get(other).copied().unwrap_or(0)
                }
            }
        };
        let next_to = to_cur.checked_add(amount).ok_or(EconomyError::Overflow)?;
        if next_to > MAX_BALANCE {
            return Err(EconomyError::Overflow);
        }
        let next_from = from_cur - amount;

        if let Some(acc) = self.accounts.get_mut(&from_key) {
            match acct.as_str() {
                "cash" => acc.cash = next_from,
                "bank" => acc.bank = next_from,
                other => {
                    acc.custom_accounts.insert(other.to_owned(), next_from);
                }
            }
        }
        if let Some(acc) = self.accounts.get_mut(&to_key) {
            match acct.as_str() {
                "cash" => acc.cash = next_to,
                "bank" => acc.bank = next_to,
                other => {
                    acc.custom_accounts.insert(other.to_owned(), next_to);
                }
            }
        }
        self.commit(undo)?;
        Ok((next_from, next_to))
    }

    /// Inserts or replaces an account snapshot directly in memory without triggering JSON writes.
    pub fn upsert_account_in_memory(&mut self, account: PlayerAccount) {
        self.accounts.insert(normalize_id(&account.cta_id), account);
    }

    /// Decodes a canonical `id:qty:weight|...` inventory CSV from SQLite storage.
    pub fn decode_items_csv(csv: &str) -> BTreeMap<String, InventoryItem> {
        let mut out = BTreeMap::new();
        for entry in csv.split('|').filter(|t| !t.is_empty()) {
            let parts: Vec<&str> = entry.split(':').collect();
            if parts.len() == 3
                && let (Ok(id), Ok(qty), Ok(wt)) = (
                    validate_item_id(parts[0]),
                    parts[1].parse::<u32>(),
                    parts[2].parse::<f32>(),
                )
                && wt.is_finite()
                && wt >= 0.0
            {
                out.insert(
                    id.clone(),
                    InventoryItem {
                        id,
                        quantity: qty.min(MAX_ITEM_STACK),
                        unit_weight: wt,
                    },
                );
            }
        }
        out
    }

    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn get(&self, cta_id: &str) -> Option<&PlayerAccount> {
        self.accounts.get(&normalize_id(cta_id))
    }

    /// Ensures an account exists for `cta_id` with default starting cash & bank balances.
    pub fn ensure_account(&mut self, cta_id: &str) -> &PlayerAccount {
        let key = normalize_id(cta_id);
        if !self.accounts.contains_key(&key) {
            self.accounts
                .insert(key.clone(), PlayerAccount::new(key.clone()));
            // A fresh default account holds no progress; it is saved with the next change.
            if let Err(err) = self.save() {
                tracing::warn!(%err, "economy.json save failed after creating an account");
            }
        }
        self.accounts
            .entry(key.clone())
            .or_insert_with(|| PlayerAccount::new(key))
    }

    /// Adjusts cash by `delta` (positive or negative), enforcing `[0, MAX_BALANCE]`.
    fn give_cash_inner(&mut self, cta_id: &str, delta: i64) -> Result<i64, EconomyError> {
        let key = normalize_id(cta_id);
        let undo = self.undo_point(&[&key]);
        let acc = self
            .accounts
            .entry(key.clone())
            .or_insert_with(|| PlayerAccount::new(key));
        let next = acc.cash.checked_add(delta).ok_or(EconomyError::Overflow)?;
        if next < 0 {
            return Err(EconomyError::InsufficientFunds);
        }
        if next > MAX_BALANCE {
            return Err(EconomyError::Overflow);
        }
        acc.cash = next;
        self.commit(undo)?;
        Ok(next)
    }

    /// Server-authoritative cash transfer between two distinct Ed25519 identities.
    fn transfer_cash_inner(
        &mut self,
        from_cta: &str,
        to_cta: &str,
        amount: i64,
    ) -> Result<(i64, i64), EconomyError> {
        if amount <= 0 {
            return Err(EconomyError::InvalidAmount);
        }
        let from_key = normalize_id(from_cta);
        let to_key = normalize_id(to_cta);
        if from_key == to_key {
            return Err(EconomyError::SelfTransfer);
        }
        let undo = self.undo_point(&[&from_key, &to_key]);

        let from_cash = self
            .accounts
            .entry(from_key.clone())
            .or_insert_with(|| PlayerAccount::new(from_key.clone()))
            .cash;
        let to_cash = self
            .accounts
            .entry(to_key.clone())
            .or_insert_with(|| PlayerAccount::new(to_key.clone()))
            .cash;

        if from_cash < amount {
            return Err(EconomyError::InsufficientFunds);
        }
        let next_to = to_cash.checked_add(amount).ok_or(EconomyError::Overflow)?;
        if next_to > MAX_BALANCE {
            return Err(EconomyError::Overflow);
        }
        let next_from = from_cash - amount;
        if let Some(acc) = self.accounts.get_mut(&from_key) {
            acc.cash = next_from;
        }
        if let Some(acc) = self.accounts.get_mut(&to_key) {
            acc.cash = next_to;
        }
        self.commit(undo)?;
        Ok((next_from, next_to))
    }

    /// Atomically verifies funds + inventory weight/stack caps, deducts `cost`, and grants `qty` items.
    fn purchase_item_inner(
        &mut self,
        cta_id: &str,
        cost: i64,
        item_id: &str,
        qty: u32,
        unit_weight: f32,
    ) -> Result<i64, EconomyError> {
        if cost < 0 || qty == 0 || !unit_weight.is_finite() || unit_weight < 0.0 {
            return Err(EconomyError::InvalidAmount);
        }
        let clean_item = validate_item_id(item_id)?;
        let key = normalize_id(cta_id);
        let undo = self.undo_point(&[&key]);
        let acc = self
            .accounts
            .entry(key.clone())
            .or_insert_with(|| PlayerAccount::new(key));
        if acc.cash < cost {
            return Err(EconomyError::InsufficientFunds);
        }
        let cur_qty = acc.items.get(&clean_item).map_or(0, |i| i.quantity);
        let next_qty = cur_qty
            .checked_add(qty)
            .filter(|&q| q <= MAX_ITEM_STACK)
            .ok_or(EconomyError::StackLimitExceeded {
                max: MAX_ITEM_STACK,
            })?;
        let added_weight = unit_weight * (qty as f32);
        if acc.current_weight() + added_weight > acc.max_weight + 1e-4 {
            return Err(EconomyError::WeightLimitExceeded);
        }

        // Keep the stack's total weight: overwriting `unit_weight` re-priced items already held
        // (a 0-weight purchase made a whole stack weightless and bypassed `max_weight`).
        let held_weight = acc
            .items
            .get(&clean_item)
            .map_or(0.0, |i| i.unit_weight * (i.quantity as f32));
        let stack_unit_weight = (held_weight + added_weight) / (next_qty as f32);
        acc.cash -= cost;
        acc.items.insert(
            clean_item.clone(),
            InventoryItem {
                id: clean_item,
                quantity: next_qty,
                unit_weight: stack_unit_weight,
            },
        );
        let remaining = acc.cash;
        self.commit(undo)?;
        Ok(remaining)
    }

    /// Grants an authorized weapon hash into `cta_id`'s persistent loadout.
    pub fn grant_weapon(&mut self, cta_id: &str, weapon_hash: u32) -> bool {
        if weapon_hash == 0 {
            return false;
        }
        let key = normalize_id(cta_id);
        let undo = self.undo_point(&[&key]);
        let acc = self
            .accounts
            .entry(key.clone())
            .or_insert_with(|| PlayerAccount::new(key));
        let inserted = acc.weapons.insert(weapon_hash);
        // `false` when the grant could not be saved (it was undone).
        inserted && self.commit(undo).is_ok()
    }

    /// Revokes a weapon hash from `cta_id`'s loadout.
    pub fn revoke_weapon(&mut self, cta_id: &str, weapon_hash: u32) -> bool {
        let key = normalize_id(cta_id);
        let undo = self.undo_point(&[&key]);
        let removed = self
            .accounts
            .get_mut(&key)
            .is_some_and(|a| a.weapons.remove(&weapon_hash));
        // `false` when the removal could not be saved (it was undone).
        removed && self.commit(undo).is_ok()
    }

    /// Checks whether `cta_id` is authorized to fire `weapon_hash` (`0` = unarmed always allowed).
    /// A FiveM weapon hash that was granted covers the game item clients equip for it
    /// ([`americasm_proto::game_weapons::game_item_for`]), and the other way round.
    pub fn owns_weapon(&self, cta_id: &str, weapon_hash: u32) -> bool {
        use americasm_proto::game_weapons::game_item_for;
        if weapon_hash == 0 {
            return true;
        }
        let item = game_item_for(weapon_hash);
        self.accounts.get(&normalize_id(cta_id)).is_some_and(|a| {
            a.weapons
                .iter()
                .any(|&w| w == weapon_hash || game_item_for(w) == item)
        })
    }

    /// Persists all economy accounts atomically to `economy.json`.
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(msg) = &self.save_blocked {
            return Err(io::Error::other(msg.clone()));
        }
        crate::character_store::atomic_write_file(path, self.to_json().as_bytes())
    }

    /// Pure-Rust human-readable JSON serializer (zero external JSON crate).
    pub fn to_json(&self) -> String {
        let mut out = String::from("[\n");
        for (idx, acc) in self.accounts.values().enumerate() {
            if idx > 0 {
                out.push_str(",\n");
            }
            let weapons_csv = acc
                .weapons
                .iter()
                .map(|w| w.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let items_csv = acc
                .items
                .values()
                .map(|i| format!("{}:{}:{:.3}", escape_json(&i.id), i.quantity, i.unit_weight))
                .collect::<Vec<_>>()
                .join("|");
            let custom_csv = Self::encode_custom_accounts_csv(&acc.custom_accounts);
            out.push_str(&format!(
                concat!(
                    "  {{\n",
                    "    \"cta_id\": \"{}\",\n",
                    "    \"cash\": {},\n",
                    "    \"bank\": {},\n",
                    "    \"max_weight\": {:.3},\n",
                    "    \"weapons\": \"{}\",\n",
                    "    \"items\": \"{}\",\n",
                    "    \"custom_accounts\": \"{}\"\n",
                    "  }}"
                ),
                escape_json(&acc.cta_id),
                acc.cash,
                acc.bank,
                acc.max_weight,
                weapons_csv,
                items_csv,
                escape_json(&custom_csv),
            ));
        }
        out.push_str("\n]\n");
        out
    }
}

fn normalize_id(cta_id: &str) -> String {
    cta_id.trim().to_ascii_lowercase()
}

fn validate_item_id(id: &str) -> Result<String, EconomyError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 48
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(EconomyError::InvalidItem(id.to_owned()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn unquote_json(s: &str) -> String {
    let t = s.trim();
    if let Some(inner) = t.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else {
        t.to_owned()
    }
}

/// Parses the `economy.json` layout this module writes. The whole document must be valid,
/// every object must become an account and every known value must parse; anything else is an
/// error rather than a silently smaller store.
fn parse_economy_json(text: &str) -> Result<Vec<PlayerAccount>, String> {
    let objects = crate::character_store::json_object_array_len(text)?;
    let bad = |key: &str, val: &str| format!("bad value for {key}: {val}");
    let mut out = Vec::new();
    let mut in_obj = false;
    let mut cur = PlayerAccount::new(String::new());

    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('{') {
            in_obj = true;
            cur = PlayerAccount::new(String::new());
            continue;
        }
        if line.starts_with('}') {
            if in_obj && cur.cta_id.is_empty() {
                return Err(format!("economy account {} has no cta_id", out.len() + 1));
            }
            if in_obj {
                out.push(cur.clone());
            }
            in_obj = false;
            continue;
        }
        if !in_obj {
            continue;
        }
        let line = line.trim_end_matches(',');
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = unquote_json(k.trim());
        let val = v.trim();
        match key.as_str() {
            "cta_id" => cur.cta_id = normalize_id(&unquote_json(val)),
            "cash" => {
                let n = val.parse::<i64>().map_err(|_| bad(&key, val))?;
                cur.cash = n.clamp(0, MAX_BALANCE);
            }
            "bank" => {
                let n = val.parse::<i64>().map_err(|_| bad(&key, val))?;
                cur.bank = n.clamp(0, MAX_BALANCE);
            }
            "max_weight" => {
                let w = val.parse::<f32>().map_err(|_| bad(&key, val))?;
                if w.is_finite() && w > 0.0 {
                    cur.max_weight = w;
                }
            }
            "weapons" => {
                let s = unquote_json(val);
                for tok in s.split(',').filter(|t| !t.is_empty()) {
                    let h = tok.parse::<u32>().map_err(|_| bad(&key, val))?;
                    if h != 0 {
                        cur.weapons.insert(h);
                    }
                }
            }
            "items" => {
                let s = unquote_json(val);
                for entry in s.split('|').filter(|t| !t.is_empty()) {
                    let parts: Vec<&str> = entry.split(':').collect();
                    if parts.len() == 3
                        && let (Ok(id), Ok(qty), Ok(wt)) = (
                            validate_item_id(parts[0]),
                            parts[1].parse::<u32>(),
                            parts[2].parse::<f32>(),
                        )
                        && wt.is_finite()
                        && wt >= 0.0
                    {
                        cur.items.insert(
                            id.clone(),
                            InventoryItem {
                                id,
                                quantity: qty.min(MAX_ITEM_STACK),
                                unit_weight: wt,
                            },
                        );
                    } else {
                        return Err(bad(&key, entry));
                    }
                }
            }
            "custom_accounts" => {
                let s = unquote_json(val);
                cur.custom_accounts = EconomyStore::decode_custom_accounts_csv(&s);
            }
            _ => {}
        }
    }
    if out.len() != objects {
        return Err(format!(
            "read {} of {objects} economy accounts (unexpected layout)",
            out.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authoritative_economy_transfers_inventory_weapons_and_json_roundtrip() {
        let mut store = EconomyStore::new();
        let alice = "cta:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let bob = "cta:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        assert_eq!(store.ensure_account(alice).cash, DEFAULT_STARTING_CASH);
        assert_eq!(store.give_cash(alice, 1_500), Ok(2_000));

        // Transfer validated; overdraft & self-transfer rejected.
        assert_eq!(store.transfer_cash(alice, bob, 750), Ok((1_250, 1_250)));
        assert_eq!(
            store.transfer_cash(alice, bob, 5_000),
            Err(EconomyError::InsufficientFunds)
        );
        assert_eq!(
            store.transfer_cash(alice, alice, 10),
            Err(EconomyError::SelfTransfer)
        );

        // Purchase enforces weight & cash limits.
        assert_eq!(store.purchase_item(alice, 250, "medkit", 5, 2.5), Ok(1_000));
        assert_eq!(
            store.purchase_item(alice, 100, "anvil", 10, 10.0),
            Err(EconomyError::WeightLimitExceeded)
        );

        // Weapon loadout ownership enforcement.
        assert!(!store.owns_weapon(alice, 0x1b06_d571));
        assert!(store.grant_weapon(alice, 0x1b06_d571));
        assert!(store.owns_weapon(alice, 0x1b06_d571));
        // Clients equip and report the game's pistol item for `WEAPON_PISTOL`.
        assert!(store.owns_weapon(alice, 0x29eb_8ae0));
        assert!(!store.owns_weapon(alice, 0x6370_1876));
        assert!(store.owns_weapon(alice, 0)); // unarmed always allowed

        // JSON persistence roundtrip.
        let parsed = parse_economy_json(&store.to_json()).unwrap();
        assert_eq!(parsed.len(), 2);
        let a_parsed = parsed.iter().find(|a| a.cta_id == alice).unwrap();
        assert_eq!(a_parsed.cash, 1_000);
        assert!(a_parsed.weapons.contains(&0x1b06_d571));
        assert_eq!(a_parsed.items["medkit"].quantity, 5);
    }

    #[test]
    fn refused_calls_do_not_create_accounts() {
        let mut store = EconomyStore::new();
        let (a, b) = ("cta:ghost", "cta:ghost2");
        assert!(store.remove_money(a, "cash", i64::MAX).is_err());
        assert!(store.transfer_money(a, b, "cash", i64::MAX).is_err());
        assert!(store.transfer_cash(a, b, i64::MAX).is_err());
        assert!(store.purchase_item(a, i64::MAX, "medkit", 1, 0.5).is_err());
        assert!(store.give_cash(a, i64::MIN + 1).is_err());
        assert!(store.get(a).is_none() && store.get(b).is_none());
        // A successful call still creates it.
        assert!(store.give_cash(a, 1).is_ok());
        assert!(store.get(a).is_some());
    }

    #[test]
    fn repurchasing_a_stack_keeps_its_total_weight() {
        let mut store = EconomyStore::new();
        let a = "cta:weight";
        assert!(store.purchase_item(a, 0, "anvil", 2, 10.0).is_ok());
        // A zero-weight re-buy must not lighten the 20 kg already held.
        assert!(store.purchase_item(a, 0, "anvil", 1, 0.0).is_ok());
        let acc = store.get(a).unwrap();
        assert_eq!(acc.items["anvil"].quantity, 3);
        assert!((acc.current_weight() - 20.0).abs() < 1e-3);
    }

    #[test]
    fn windows_consecutive_saves_and_custom_accounts_json_roundtrip() {
        let tmp =
            std::env::temp_dir().join(format!("larp_econ_save_twice_{}.json", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let mut store = EconomyStore::load_or_empty(&tmp);
        let cta = "cta:11112222333344445555666677778888";
        assert_eq!(store.set_money(cta, "crypto", 777), Ok(777));
        store.save().expect("first economy.json save must succeed");
        assert_eq!(store.add_money(cta, "crypto", 223), Ok(1_000));
        store
            .save()
            .expect("second consecutive save over existing file must succeed on Windows");

        let reloaded = EconomyStore::load_or_empty(&tmp);
        assert_eq!(reloaded.get_money(cta, "crypto"), Ok(1_000));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn failed_save_is_reported_and_undone() {
        let dir = std::env::temp_dir().join(format!("larp_econ_fail_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("economy.json");
        let mut store = EconomyStore::load(&path).unwrap();
        let (alice, bob) = ("cta:alice", "cta:bob");
        assert_eq!(store.set_money(alice, "bank", 1_000), Ok(1_000));
        let saved = fs::read_to_string(&path).unwrap();

        // The temporary file cannot be created (a directory is in the way): saves fail.
        fs::create_dir_all(dir.join("economy.json.tmp")).unwrap();
        assert!(matches!(
            store.transfer_money(alice, bob, "bank", 400),
            Err(EconomyError::Persistence(_))
        ));
        assert_eq!(store.get_money(alice, "bank"), Ok(1_000), "debit undone");
        assert!(store.get(bob).is_none(), "credit undone");
        assert!(matches!(
            store.purchase_item(alice, 0, "medkit", 1, 0.5),
            Err(EconomyError::Persistence(_))
        ));
        assert!(store.get(alice).unwrap().items.is_empty());
        assert!(!store.grant_weapon(alice, 0x1b06_d571));
        assert!(!store.owns_weapon(alice, 0x1b06_d571));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            saved,
            "old file untouched"
        );

        fs::remove_dir_all(dir.join("economy.json.tmp")).unwrap();
        assert_eq!(
            store.transfer_money(alice, bob, "bank", 400),
            Ok((600, 5_400))
        );
        let reloaded = EconomyStore::load(&path).unwrap();
        assert_eq!(reloaded.get_money(bob, "bank"), Ok(5_400));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_file_is_never_loaded_as_empty_or_overwritten() {
        let dir = std::env::temp_dir().join(format!("larp_econ_damaged_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("economy.json");
        let mut store = EconomyStore::load(&path).unwrap();
        assert_eq!(store.set_money("cta:a", "cash", 10), Ok(10));
        assert_eq!(store.set_money("cta:b", "cash", 20), Ok(20));
        let full = fs::read_to_string(&path).unwrap();

        let cut = &full[..full.len() * 3 / 4];
        fs::write(&path, cut).unwrap();
        assert!(EconomyStore::load(&path).is_err(), "strict load refuses it");
        let mut fallback = EconomyStore::load_or_empty(&path);
        assert!(fallback.is_empty());
        assert!(matches!(
            fallback.set_money("cta:c", "cash", 5),
            Err(EconomyError::Persistence(_))
        ));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            cut,
            "damaged file kept as is"
        );
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().contains(".damaged-")),
            "a copy of the damaged file is kept for recovery"
        );

        fs::write(&path, full.replacen("\"cash\": 10", "\"cash\": ten", 1)).unwrap();
        assert!(
            EconomyStore::load(&path).is_err(),
            "a bad value is damage, not a default"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
