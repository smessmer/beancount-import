use std::collections::{hash_map::Entry, HashMap};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use super::{
    account::{Account, PlaidAccountInfo},
    AccessToken, AccountId,
};

#[derive(Serialize, Deserialize, Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct BankConnection {
    name: String,
    access_token: AccessToken,
    accounts: HashMap<AccountId, Account>,
}

impl BankConnection {
    pub fn new(
        name: String,
        access_token: AccessToken,
        accounts: HashMap<AccountId, Account>,
    ) -> Self {
        Self {
            name,
            access_token,
            accounts,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn access_token(&self) -> &AccessToken {
        &self.access_token
    }

    pub fn accounts(&self) -> impl Iterator<Item = (&AccountId, &Account)> {
        self.accounts.iter()
    }

    pub fn accounts_mut(&mut self) -> impl Iterator<Item = (&AccountId, &mut Account)> {
        self.accounts.iter_mut()
    }

    pub fn account(&self, account_id: &AccountId) -> Option<&Account> {
        self.accounts.get(account_id)
    }

    pub fn account_mut(&mut self, account_id: &AccountId) -> Option<&mut Account> {
        self.accounts.get_mut(account_id)
    }

    /// Return only those accounts that aren't part of this connection yet, keeping their order.
    pub fn filter_unknown_accounts(
        &self,
        accounts: Vec<(AccountId, PlaidAccountInfo)>,
    ) -> Vec<(AccountId, PlaidAccountInfo)> {
        accounts
            .into_iter()
            .filter(|(id, _)| !self.accounts.contains_key(id))
            .collect()
    }

    /// Whether transactions of this connection were already exported.
    pub fn has_exported_transactions(&self) -> bool {
        self.accounts
            .values()
            .filter_map(|account| account.account.as_ref())
            .any(|account| account.transactions.has_exported())
    }

    /// Use a new sign-in for this connection. A new sign-in has new IDs for all accounts and transactions.
    /// So accounts that are shared again get their new ID and lose their transactions, those have to be
    /// downloaded again. Accounts that aren't shared anymore stay as they are, with their transactions.
    /// Returns the shared accounts that aren't part of this connection yet.
    pub fn relink(
        &mut self,
        access_token: AccessToken,
        shared_accounts: Vec<(AccountId, PlaidAccountInfo)>,
    ) -> Vec<(AccountId, PlaidAccountInfo)> {
        self.access_token = access_token;
        let mut old_accounts = std::mem::take(&mut self.accounts);
        let mut unknown_accounts = vec![];
        for (id, shared) in shared_accounts {
            let mut matching_ids = old_accounts
                .iter()
                .filter(|(_, old)| is_same_account(&old.plaid_account_info, &shared))
                .map(|(old_id, _)| old_id.clone());
            match (matching_ids.next(), matching_ids.next()) {
                (Some(old_id), None) => {
                    let old = old_accounts
                        .remove(&old_id)
                        .expect("We just found this account");
                    self.accounts.insert(id, old.without_transactions(shared));
                }
                // Either there is no match or it is ambiguous
                _ => unknown_accounts.push((id, shared)),
            }
        }
        self.accounts.extend(old_accounts);
        unknown_accounts
    }

    /// Add a new account. If there already is an account with the same Beancount name, the new one replaces it.
    pub fn add_or_replace_account(&mut self, account_id: AccountId, account: Account) {
        if let Some(new) = &account.account {
            self.accounts.retain(|_, existing| {
                existing.account.as_ref().map_or(true, |existing| {
                    existing.beancount_account_info != new.beancount_account_info
                })
            });
        }
        self.accounts.insert(account_id, account);
    }

    /// Add a new account. Fails if the account already exists, so that its transactions can't get lost.
    pub fn add_account(&mut self, account_id: AccountId, account: Account) -> Result<()> {
        match self.accounts.entry(account_id) {
            Entry::Occupied(entry) => bail!("Account {:?} already exists", entry.key()),
            Entry::Vacant(entry) => {
                entry.insert(account);
                Ok(())
            }
        }
    }
}

/// Whether two sign-ins mean the same account. The account IDs can't tell, they are different for each sign-in.
fn is_same_account(a: &PlaidAccountInfo, b: &PlaidAccountInfo) -> bool {
    a.mask.is_some() && a.mask == b.mask && a.type_ == b.type_ && a.subtype == b.subtype
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        AccountType, AddOrVerifyResult, Amount, BeancountAccountInfo, Transaction, TransactionId,
        TransactionInfo,
    };
    use chrono::NaiveDate;
    use rust_decimal::Decimal;

    fn account_with_mask(name: &str, mask: &str) -> PlaidAccountInfo {
        PlaidAccountInfo {
            mask: Some(mask.to_string()),
            ..account_info(name)
        }
    }

    fn beancount_name(name: &str) -> BeancountAccountInfo {
        BeancountAccountInfo {
            ty: AccountType::Assets,
            name_parts: vec![name.to_string()],
        }
    }

    /// An account with one transaction
    fn connected_account(name: &str, mask: &str, already_exported: bool) -> Account {
        let mut account =
            Account::new_connected(account_with_mask(name, mask), beancount_name(name));
        let mut transaction = Transaction::new(TransactionInfo {
            posted_date: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            authorized_date: None,
            category: None,
            amount: Amount {
                amount: Decimal::ONE,
                iso_currency_code: None,
            },
            merchant_name: None,
            description_or_merchant_name: None,
            original_description: None,
            transaction_type: None,
            location: None,
            check_number: None,
            associated_website: None,
        });
        transaction.already_exported = already_exported;
        let result = account
            .account
            .as_mut()
            .unwrap()
            .add_or_verify_transaction(TransactionId(format!("{name}/1")), transaction);
        assert!(matches!(result, AddOrVerifyResult::Added));
        account
    }

    /// A connection with a savings account and a card, each with one transaction
    fn connection_with_transactions(already_exported: bool) -> BankConnection {
        BankConnection::new(
            "Bank".to_string(),
            AccessToken::new("old-token".to_string()),
            HashMap::from([
                (
                    id("old-savings"),
                    connected_account("Savings", "1", already_exported),
                ),
                (id("old-card"), connected_account("Card", "2", false)),
            ]),
        )
    }

    fn num_transactions(connection: &BankConnection, account_id: &str) -> usize {
        let account = connection.account(&id(account_id)).unwrap();
        account.account.as_ref().unwrap().transactions.len()
    }

    #[test]
    fn relink_keeps_known_accounts_and_returns_unknown_ones() {
        let mut connection = connection_with_transactions(false);

        let unknown_accounts = connection.relink(
            AccessToken::new("new-token".to_string()),
            vec![
                (id("new-checking"), account_with_mask("Checking", "3")),
                (id("new-savings"), account_with_mask("Renamed Savings", "1")),
            ],
        );

        assert_eq!("Bank", connection.name());
        assert_eq!("new-token", connection.access_token().get());
        assert_eq!(
            vec![(id("new-checking"), account_with_mask("Checking", "3"))],
            unknown_accounts
        );
        assert_eq!(2, connection.accounts().count());
        // Savings has the new ID, keeps its Beancount name, and its transactions are downloaded again
        assert_eq!(
            Some(&Account::new_connected(
                account_with_mask("Renamed Savings", "1"),
                beancount_name("Savings")
            )),
            connection.account(&id("new-savings"))
        );
        assert_eq!(0, num_transactions(&connection, "new-savings"));
        // The card isn't shared anymore and keeps its transactions
        assert_eq!(1, num_transactions(&connection, "old-card"));
    }

    #[test]
    fn relink_does_not_guess_if_two_accounts_match() {
        let mut connection = connection_with_transactions(false);
        connection
            .add_account(
                id("old-savings-2"),
                connected_account("Savings2", "1", false),
            )
            .unwrap();
        let shared = vec![(id("new-savings"), account_with_mask("Savings", "1"))];

        let unknown_accounts =
            connection.relink(AccessToken::new("new-token".to_string()), shared.clone());

        assert_eq!(shared, unknown_accounts);
        assert_eq!(3, connection.accounts().count());
    }

    #[test]
    fn add_or_replace_account_replaces_the_account_with_the_same_beancount_name() {
        let mut connection = connection_with_transactions(false);
        let savings =
            Account::new_connected(account_with_mask("Savings", "9"), beancount_name("Savings"));

        connection.add_or_replace_account(id("new-savings"), savings.clone());

        assert_eq!(2, connection.accounts().count());
        assert_eq!(None, connection.account(&id("old-savings")));
        assert_eq!(Some(&savings), connection.account(&id("new-savings")));
        assert_eq!(1, num_transactions(&connection, "old-card"));
    }

    #[test]
    fn has_exported_transactions() {
        assert!(!connection_with_savings().has_exported_transactions());
        assert!(!connection_with_transactions(false).has_exported_transactions());
        assert!(connection_with_transactions(true).has_exported_transactions());
    }

    fn account_info(name: &str) -> PlaidAccountInfo {
        PlaidAccountInfo {
            name: name.to_string(),
            official_name: None,
            mask: None,
            type_: "depository".to_string(),
            subtype: None,
        }
    }

    fn id(id: &str) -> AccountId {
        AccountId::new(id.to_string())
    }

    fn connection_with_savings() -> BankConnection {
        BankConnection::new(
            "Bank".to_string(),
            AccessToken::new("token".to_string()),
            HashMap::from([(id("1"), Account::new_unconnected(account_info("Savings")))]),
        )
    }

    #[test]
    fn filter_unknown_accounts_leaves_out_existing_accounts() {
        let new_accounts = connection_with_savings().filter_unknown_accounts(vec![
            (id("2"), account_info("Checking")),
            (id("1"), account_info("Savings")),
            (id("3"), account_info("Card")),
        ]);
        assert_eq!(
            vec![
                (id("2"), account_info("Checking")),
                (id("3"), account_info("Card")),
            ],
            new_accounts
        );
    }

    #[test]
    fn add_account_adds_a_new_account() {
        let mut connection = connection_with_savings();
        let checking = Account::new_unconnected(account_info("Checking"));
        connection.add_account(id("2"), checking.clone()).unwrap();
        assert_eq!(Some(&checking), connection.account(&id("2")));
        assert_eq!(2, connection.accounts().count());
    }

    #[test]
    fn add_account_does_not_replace_an_existing_account() {
        let mut connection = connection_with_savings();
        connection
            .add_account(id("1"), Account::new_unconnected(account_info("Other")))
            .unwrap_err();
        assert_eq!(
            Some(&Account::new_unconnected(account_info("Savings"))),
            connection.account(&id("1"))
        );
    }
}
