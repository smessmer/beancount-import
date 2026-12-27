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

#[cfg(test)]
mod tests {
    use super::*;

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
