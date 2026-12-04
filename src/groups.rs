//! Account groups: many funded accounts for tests that need many users, e.g. a hundred
//! parties driving one program. Each group keeps its keys in one LEZ wallet and lists them in
//! `accounts.json`, so `lez_core`, the LEZ wallet and scripts can all use them.
//!
//! ```text
//! accounts/<name>/wallet/          a LEZ wallet holding the group's keys
//! accounts/<name>/accounts.json    the amount each account is funded with, and the accounts
//! ```
//!
//! A group that exists when a chain starts is funded at genesis, so any number of accounts is
//! ready at once. One added to a running chain is funded one transfer at a time.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::account::PublicId;
use crate::envfile::check_name;
use crate::home::{read_dir_if_present, write_json};

/// A group's wallet directory, beside its `accounts.json`.
pub const WALLET_DIR: &str = "wallet";

/// The most accounts one group holds. Genesis takes every one of them.
pub const MAX_ACCOUNTS: usize = 10_000;

/// A name for a new account group: as `check_name` takes it, and not ending in `-wallet`, whose
/// variable would be another group's `_WALLET` one.
pub fn check_group_name(name: &str) -> Result<()> {
    check_name("account group", name)?;
    if name.ends_with("-wallet") {
        anyhow::bail!(
            "account group {name}: a name can't end in `-wallet`, whose variable is another \
             group's wallet directory"
        );
    }
    Ok(())
}

/// A group's size and per-account amount, as `accounts new` and the project file take them.
pub fn check_spec(count: usize, amount: u64) -> anyhow::Result<()> {
    if count == 0 || count > MAX_ACCOUNTS {
        anyhow::bail!("an account group's count must be 1 to {MAX_ACCOUNTS}");
    }
    if amount == 0 {
        anyhow::bail!("an account group's amount can't be 0");
    }
    Ok(())
}

/// What `accounts.json` holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    /// What each account is funded with, in lepta.
    pub amount: u64,
    pub accounts: Vec<GroupAccount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupAccount {
    /// Its place in the group, from 0.
    pub index: usize,
    /// Base58, the form the LEZ wallet takes as `Public/<id>`.
    pub id: PublicId,
    /// Hex, the form `lez_core` takes.
    pub hex: String,
    /// Its initial key, in hex: what genesis funds, and `send --to-initial-key` pays.
    pub key: String,
}

impl GroupAccount {
    /// Its initial key, once checked to name this account: genesis and payments by key would
    /// otherwise fund another. A group made for an older LEZ has a key of another form.
    pub fn checked_key(&self) -> Result<&str> {
        if PublicId::of_initial_key(&self.key).ok().as_ref() != Some(&self.id) {
            anyhow::bail!(
                "{} has a key in accounts.json that isn't its initial key, e.g. one an older LEZ \
                 made: delete its group, and `up` makes it again",
                self.id.wallet_form()
            );
        }
        Ok(&self.key)
    }
}

#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    dir: PathBuf,
}

impl Group {
    pub fn new(groups_dir: &Path, name: &str) -> Result<Self> {
        check_name("account group", name)?;
        Ok(Self {
            name: name.to_owned(),
            dir: groups_dir.join(name),
        })
    }

    pub fn wallet_dir(&self) -> PathBuf {
        self.dir.join(WALLET_DIR)
    }

    /// The group wallet's `storage.json`, which the LEZ wallet writes on first use.
    pub fn wallet_storage(&self) -> PathBuf {
        self.wallet_dir().join(crate::wallet_storage::STORAGE_FILE)
    }

    /// Marks the group as on a new chain. `forget_old_chain` clears it.
    pub fn mark_new_chain(&self) -> Result<()> {
        crate::wallet_storage::mark_new_chain(&self.dir)
    }

    /// Makes the group's wallet forget the old chain, if the group is marked as on a new one.
    /// An app with the wallet open would write the old chain back: stop it first.
    pub fn forget_old_chain(&self) -> Result<()> {
        if !crate::wallet_storage::marked_new_chain(&self.dir) {
            return Ok(());
        }
        crate::wallet_storage::forget_chain_in(&self.wallet_storage())?;
        crate::wallet_storage::clear_new_chain(&self.dir)
    }

    pub fn manifest(&self) -> PathBuf {
        self.dir.join("accounts.json")
    }

    /// The stored info, or an empty group.
    pub fn info(&self) -> Result<GroupInfo> {
        match std::fs::read_to_string(self.manifest()) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("reading {}", self.manifest().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GroupInfo::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.manifest().display())),
        }
    }

    pub fn save_info(&self, info: &GroupInfo) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        write_json(&self.manifest(), &serde_json::to_value(info)?)
    }

    /// `info` with `accounts` (each id with its initial key) appended, numbered after the
    /// accounts it has.
    pub fn extended(mut info: GroupInfo, accounts: Vec<(PublicId, String)>) -> GroupInfo {
        let start = info.accounts.len();
        info.accounts.extend(
            accounts
                .into_iter()
                .enumerate()
                .map(|(i, (id, key))| GroupAccount {
                    index: start + i,
                    hex: id.hex(),
                    id,
                    key,
                }),
        );
        info
    }
}

/// The groups under `dir`, by name.
pub fn list(dir: &Path) -> Result<Vec<Group>> {
    let mut groups = Vec::new();
    for entry in read_dir_if_present(dir)?.into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Groups made before names ending in `-wallet` were refused still count.
        if entry.path().is_dir() && check_name("account group", &name).is_ok() {
            groups.push(Group::new(dir, &name)?);
        }
    }
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "HpavNGFYxjyhLsy171aXsvv146yUeXmRWiho22uvT43d";
    const B: &str = "6YvesSEDWW25kpi8SSki2c8o5m3uACsigvGnNQ6wMruh";

    #[test]
    fn trusts_a_recorded_key_only_when_it_names_its_account() {
        let secret = "01".repeat(32);
        let key = crate::account::initial_key_of(&secret).unwrap();
        let id = PublicId::of_initial_key(&key).unwrap();
        let info = Group::extended(GroupInfo::default(), vec![(id, key.clone())]);
        assert_eq!(info.accounts[0].checked_key().unwrap(), key);
        let wrong = Group::extended(
            GroupInfo::default(),
            vec![(PublicId::parse(A).unwrap(), key)],
        );
        let err = wrong.accounts[0].checked_key().unwrap_err();
        assert!(err.to_string().contains("delete its group"), "{err}");
        // A public key as logos-devnet 0.10.0 recorded it for LEZ v0.4.0-rc3.
        let old = Group::extended(
            GroupInfo::default(),
            vec![(PublicId::parse(A).unwrap(), "ab".repeat(32))],
        );
        let err = old.accounts[0].checked_key().unwrap_err();
        assert!(err.to_string().contains("delete its group"), "{err}");
    }

    #[test]
    fn numbers_new_accounts_after_the_existing_ones() {
        let one = Group::extended(
            GroupInfo::default(),
            vec![(PublicId::parse(A).unwrap(), "aa".to_owned())],
        );
        let two = Group::extended(one, vec![(PublicId::parse(B).unwrap(), "bb".to_owned())]);
        assert_eq!(two.accounts[0].index, 0);
        assert_eq!(two.accounts[1].index, 1);
        assert_eq!(two.accounts[1].id.as_str(), B);
        assert_eq!(two.accounts[1].hex, PublicId::parse(B).unwrap().hex());
    }

    #[test]
    fn a_missing_group_is_empty_and_info_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let group = Group::new(dir.path(), "users").unwrap();
        assert_eq!(group.info().unwrap(), GroupInfo::default());
        let info = Group::extended(
            GroupInfo {
                amount: 5,
                ..GroupInfo::default()
            },
            vec![(PublicId::parse(A).unwrap(), "aa".to_owned())],
        );
        group.save_info(&info).unwrap();
        assert_eq!(group.info().unwrap(), info);
        // The file is plain JSON a script can read.
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(group.manifest()).unwrap()).unwrap();
        assert_eq!(json["accounts"][0]["id"], A);
    }

    #[test]
    fn refuses_a_name_that_clashes_with_a_wallet_variable() {
        // `users-wallet`'s variable would be `users`'s wallet directory's.
        assert!(check_group_name("users-wallet").is_err());
        assert!(check_group_name("wallets").is_ok());
        assert!(check_group_name("users").is_ok());
        // One made before the rule is still listed.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("users-wallet")).unwrap();
        let names: Vec<_> = list(dir.path())
            .unwrap()
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, ["users-wallet"]);
    }

    #[test]
    fn a_marked_group_forgets_the_old_chain_once() {
        let dir = tempfile::tempdir().unwrap();
        let group = Group::new(dir.path(), "users").unwrap();
        std::fs::create_dir_all(group.wallet_dir()).unwrap();
        let synced_to = || -> serde_json::Value {
            serde_json::from_str::<serde_json::Value>(
                &std::fs::read_to_string(group.wallet_storage()).unwrap(),
            )
            .unwrap()["last_synced_block"]
                .clone()
        };
        std::fs::write(
            group.wallet_storage(),
            crate::wallet_storage::tests::SYNCED_STORAGE,
        )
        .unwrap();
        group.forget_old_chain().unwrap();
        assert_eq!(synced_to(), 42, "not marked: nothing changes");
        group.mark_new_chain().unwrap();
        group.forget_old_chain().unwrap();
        assert_eq!(synced_to(), 0);
        std::fs::write(
            group.wallet_storage(),
            crate::wallet_storage::tests::SYNCED_STORAGE,
        )
        .unwrap();
        group.forget_old_chain().unwrap();
        assert_eq!(synced_to(), 42, "once only");
    }

    #[test]
    fn refuses_bad_names_and_lists_groups() {
        assert!(Group::new(Path::new("/x"), "Users").is_err());
        let dir = tempfile::tempdir().unwrap();
        for name in ["users", "admins", "Not-A-Group"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let names: Vec<_> = list(dir.path())
            .unwrap()
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, ["admins", "users"]);
    }
}
