use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::Engine;
use chacha20poly1305::{KeySizeUser as _, XChaCha20Poly1305};
use console::{pad_str, style, Alignment, StyledObject};
use futures::stream::FuturesUnordered;
use futures::StreamExt as _;
use indicatif::{MultiProgress, ProgressBar};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::env::VarError;
use std::path::PathBuf;
use std::time::Duration;

use crate::args::{Args, Command};
use crate::db::{
    Account, AccountId, AccountType, AddOrVerifyResult, Amount, BeancountAccountInfo, DatabaseFile,
    DatabaseV2, PlaidAccountInfo, Transaction, TransactionId,
};
use crate::export::print_exported_transactions;
use crate::terminal::{self, prompt_select, BulletPointPrinter, LineWriter};

use super::db::{BankConnection, Cipher, DbPlaidAuth, XChaCha20Poly1305Cipher};
use super::plaid_api;

const ENCRYPTION_KEY_ENCODER: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::URL_SAFE_NO_PAD;

pub async fn main(args: Args) -> Result<()> {
    let mut cli = match args.command {
        Command::Init => Cli::new_init_db(args.db_path).await?,
        _ => Cli::new_load_db(args.db_path).await?,
    };
    match args.command {
        Command::Init => cli.main_init().await?,
        Command::AddConnection => cli.main_add_connection().await?,
        Command::ListConnections => cli.main_list_connections().await?,
        Command::RemoveConnection { connection_name } => {
            cli.main_remove_connection(&connection_name).await?
        }
        Command::RenewConnection {
            connection_name,
            add_accounts,
        } => {
            cli.main_renew_connection(&connection_name, add_accounts)
                .await?
        }
        Command::RelinkConnection { connection_name } => {
            cli.main_relink_connection(&connection_name).await?
        }
        Command::AddAccounts { connection_name } => cli.main_add_accounts(&connection_name).await?,
        Command::Sync => cli.main_sync().await?,
        Command::ListTransactions => cli.main_list_transactions().await?,
        Command::ExportAll { account } => {
            cli.main_export_all_transactions(account.as_deref()).await?
        }
        Command::ExportNew { account } => {
            cli.main_export_new_transactions(account.as_deref()).await?
        }
    }
    cli.save_db().await?;
    Ok(())
}

pub struct Cli {
    db: DatabaseFile,
    plaid_api: plaid_api::Plaid,
}

impl Cli {
    pub async fn new_init_db(db_path: PathBuf) -> Result<Self> {
        if tokio::fs::try_exists(&db_path).await.unwrap() {
            bail!("Database already exists");
        }
        let client_id = terminal::prompt("Plaid Client ID").unwrap();
        let secret = terminal::prompt("Plaid Secret").unwrap();
        let db_cipher = load_or_gen_new_cipher()?;
        let db = DatabaseFile::new(
            DatabaseV2::new(DbPlaidAuth::new(client_id, secret)),
            db_path,
            db_cipher,
        );

        Ok(Self::_new(db))
    }

    pub async fn new_load_db(db_path: PathBuf) -> Result<Self> {
        let db_cipher = load_cipher_from_environment()?;
        let db = DatabaseFile::load(db_path, db_cipher)
            .await
            .with_context(||format!("Failed to load database. Is the {BEANCOUNT_PLAID_KEY_ENV_VAR} environment variable set correctly?"))?
            .ok_or_else(|| anyhow!("Database file not found"))?;
        Ok(Self::_new(db))
    }

    fn _new(db: DatabaseFile) -> Self {
        let plaid_api = plaid_api::Plaid::new(db.database().plaid_auth.to_api_auth());
        Self { db, plaid_api }
    }

    pub async fn save_db(self) -> Result<()> {
        self.db
            .save_if_modified()
            .await
            .context("Failed to save database")?;
        Ok(())
    }

    pub async fn main_init(&self) -> Result<()> {
        // Test the API connection
        plaid_api::test_connection(&self.plaid_api)
            .await
            .context("Plaid API connection failed")?;
        Ok(())
    }

    pub async fn main_add_connection(&mut self) -> Result<()> {
        let name = terminal::prompt("Enter a name for the new connection").unwrap();
        println!();
        let access_token = plaid_api::link_new_account(&self.plaid_api).await.unwrap();
        let accounts = plaid_api::get_accounts(&self.plaid_api, &access_token)
            .await
            .unwrap();
        println!();
        println!("Found {} accounts", accounts.len());
        let accounts = accounts
            .enumerate()
            .map(|(index, account)| {
                let (id, account) = account?;
                Ok(prompt_add_account(index, id, account)?)
            })
            .collect::<Result<_>>()?;
        let connection = BankConnection::new(name, access_token, accounts);
        println!();
        println!("{}", style_header("Adding connection:"));
        print_connection(&BulletPointPrinter::new_stdout(), &connection);
        self.db.database_mut().bank_connections.push(connection);
        Ok(())
    }

    pub async fn main_remove_connection(&mut self, connection_name: &str) -> Result<()> {
        let bank_connections = &mut self.db.database_mut().bank_connections;
        let index = bank_connections
            .iter()
            .position(|c| c.name() == connection_name)
            .ok_or_else(|| anyhow!("No connection found with name {connection_name}"))?;
        let connection = bank_connections.remove(index);
        println!();
        println!("{}", style_header("Removed connection:"));
        print_connection(&BulletPointPrinter::new_stdout(), &connection);
        Ok(())
    }

    pub async fn main_renew_connection(
        &mut self,
        connection_name: &str,
        add_accounts: bool,
    ) -> Result<()> {
        let connection = find_connection_mut(&mut self.db, connection_name)?;
        plaid_api::renew_account(&self.plaid_api, connection.access_token(), add_accounts)
            .await
            .with_context(|| format!("Failed to renew connection {connection_name}"))?;

        // The bank may have let the user share more accounts while signing in, even without `add_accounts`.
        // `sync` fails on accounts that aren't in the database, so add them now.
        add_new_accounts(&self.plaid_api, connection).await?;

        println!();
        println!("{}", style_header("Renewed connection:"));
        print_connection(&BulletPointPrinter::new_stdout(), &*connection);
        Ok(())
    }

    pub async fn main_relink_connection(&mut self, connection_name: &str) -> Result<()> {
        let connection = find_connection_mut(&mut self.db, connection_name)?;
        // The new sign-in has new transaction IDs, so `export-new` would export everything again.
        ensure!(
            !connection.has_exported_transactions(),
            "Transactions of connection {connection_name} were already exported, and relinking would lose track of them. Nothing was changed."
        );

        let access_token = plaid_api::link_new_account(&self.plaid_api)
            .await
            .with_context(|| format!("Failed to relink connection {connection_name}"))?;
        let accounts = plaid_api::get_accounts(&self.plaid_api, &access_token)
            .await
            .context("Failed to get the accounts of the new sign-in")?
            .collect::<Result<Vec<_>>>()?;

        println!();
        println!(
            "{}",
            style_header("Accounts shared by the bank with the new sign-in:")
        );
        for (_, account_info) in &accounts {
            println!("• {}", describe_account_info(account_info));
        }
        println!();
        println!("{}", style_header("Transactions stored so far:"));
        for (_, account) in connection.accounts() {
            if let Some(connected) = &account.account {
                println!(
                    "• {}: {}",
                    describe_account_info(&account.plaid_account_info),
                    connected.transactions.len()
                );
            }
        }
        println!();
        println!("The connection keeps its name and its accounts. The transactions of the accounts that the new sign-in shares will be downloaded again with the next `sync`.");
        if !terminal::prompt_yes_no("Use the new sign-in for this connection")? {
            bail!("Kept the old sign-in. Nothing was changed.");
        }

        let new_accounts = connection.relink(access_token, accounts);
        println!();
        println!("Found {} new accounts", new_accounts.len());
        for (index, (id, account)) in new_accounts.into_iter().enumerate() {
            let (id, account) = prompt_add_account(index, id, account)?;
            connection.add_or_replace_account(id, account);
        }

        println!();
        println!("{}", style_header("Relinked connection:"));
        print_connection(&BulletPointPrinter::new_stdout(), &*connection);
        Ok(())
    }

    pub async fn main_add_accounts(&mut self, connection_name: &str) -> Result<()> {
        let connection = find_connection_mut(&mut self.db, connection_name)?;
        add_new_accounts(&self.plaid_api, connection).await?;

        println!();
        println!("{}", style_header("Connection in the database:"));
        print_connection(&BulletPointPrinter::new_stdout(), &*connection);
        Ok(())
    }

    pub async fn main_list_connections(&self) -> Result<()> {
        println!("{}", style_header("Connections:"));
        if self.db.database().bank_connections.is_empty() {
            println!("(none)");
        } else {
            let printer = BulletPointPrinter::new_stdout();
            for connection in &self.db.database().bank_connections {
                print_connection(&printer, connection);
            }
        }
        Ok(())
    }

    pub async fn main_sync(&mut self) -> Result<()> {
        println!("{}", style_header("Syncing connections:"));
        let progress = MultiProgress::new();
        let printer = BulletPointPrinter::new_multiprogress(&progress);
        let mut sync_results: FuturesUnordered<_> = self
            .db
            .database_mut()
            .bank_connections
            .iter_mut()
            .map(|connection| async {
                let pb = progress
                    .add(ProgressBar::new_spinner().with_message(connection.name().to_string()));
                pb.enable_steady_tick(Duration::from_millis(50));
                let sync_result = Self::sync_connection(&self.plaid_api, connection)
                    .await
                    .with_context(|| format!("Failed to sync connection {}", connection.name()))?;
                pb.finish_and_clear();

                Ok::<(&mut BankConnection, SyncConnectionResult), anyhow::Error>((
                    connection,
                    sync_result,
                ))
            })
            .collect();
        let mut total_num_added = 0;
        let mut total_num_verified = 0;
        let mut total_num_ignored = 0;
        while let Some(sync_result) = sync_results.next().await {
            let (connection, sync_result) = sync_result?;
            printer.print_item(style_connection(connection));
            let printer = printer.indent();
            for (account_id, sync_result) in sync_result.account_results {
                let account = connection.account(&account_id).unwrap();

                printer.print_item(style_account(&account));
                let printer = printer.indent();
                if account.is_connected() {
                    printer.print_item(style(format!("Added: {}", sync_result.num_added)).italic());
                    printer.print_item(
                        style(format!("Verified: {}", sync_result.num_verified)).italic(),
                    );
                    total_num_added += sync_result.num_added;
                    total_num_verified += sync_result.num_verified;
                } else {
                    printer.print_item(
                        style(format!("Ignored: {}", sync_result.num_added))
                            .italic()
                            .strikethrough(),
                    );
                    total_num_ignored += sync_result.num_added;
                }
            }
        }
        progress.clear()?;
        println!();
        println!();
        println!("{}", style_header("Totals:"));
        println!("{}", style(format!("Added: {}", total_num_added)).italic());
        println!(
            "{}",
            style(format!("Verified: {}", total_num_verified)).italic()
        );
        if total_num_ignored > 0 {
            println!(
                "{}",
                style(format!("Ignored: {}", total_num_ignored))
                    .italic()
                    .strikethrough()
            );
        }
        Ok(())
    }

    async fn sync_connection(
        plaid_api: &plaid_api::Plaid,
        bank_connection: &mut BankConnection,
    ) -> Result<SyncConnectionResult> {
        let transactions =
            plaid_api::get_transactions(plaid_api, &bank_connection.access_token()).await?;

        let mut sync_result = SyncConnectionResult {
            account_results: bank_connection
                .accounts()
                .map(|(id, _)| {
                    (
                        id.clone(),
                        SyncAccountResult {
                            num_added: 0,
                            num_verified: 0,
                        },
                    )
                })
                .collect(),
        };
        for transaction in transactions {
            let account = bank_connection
                .account_mut(&transaction.account_id)
                .ok_or_else(|| {
                    anyhow!(
                        "Found transaction for account {:?} that we don't have in our database",
                        transaction.account_id,
                    )
                })?;
            if let Some(account) = &mut account.account {
                let transaction_id = transaction.transaction_id.clone();
                let add_or_verify_result = account
                    .add_or_verify_transaction(transaction.transaction_id, transaction.transaction);
                match add_or_verify_result {
                    AddOrVerifyResult::Added => {
                        sync_result.increment_num_added(&transaction.account_id);
                    }
                    AddOrVerifyResult::ExistsAndMatches => {
                        sync_result.increment_num_verified(&transaction.account_id);
                    }
                    AddOrVerifyResult::ExistsAndDoesntMatch {
                        existing_value,
                        new_value,
                    } => {
                        bail!("Transaction {transaction_id:?} already exists but doesn't match\nExisting: {existing_value:?}\nNew: {new_value:?}",);
                    }
                }
            } else {
                sync_result.increment_num_added(&transaction.account_id);
            }
        }

        Ok(sync_result)
    }

    pub async fn main_list_transactions(&mut self) -> Result<()> {
        println!("{}", style_header("Transactions:"));
        let printer = BulletPointPrinter::new_stdout();
        for connection in &self.db.database().bank_connections {
            printer.print_item(style_connection(connection));
            let printer = printer.indent();
            for account in connection.accounts() {
                if let Some(connected_account) = &account.1.account {
                    printer.print_item(style_account(account.1));
                    let printer = printer.indent();
                    let transactions = &connected_account.transactions;
                    if transactions.is_empty() {
                        printer.print_item(style("(none)").italic());
                    } else {
                        for transaction in connected_account.transactions.iter_all_sorted_by_date()
                        {
                            print_transaction(&printer, &transaction.1);
                        }
                    }
                } else {
                    printer.print_item(style_account(&account.1).strikethrough());
                }
            }
        }
        Ok(())
    }

    /// If `account_name` is set, only the connected account with that Beancount name is exported.
    pub async fn main_export_all_transactions(&self, account_name: Option<&str>) -> Result<()> {
        print_exported_transactions(self.all_transactions(account_name)?.into_iter())
    }

    /// If `account_name` is set, only the connected account with that Beancount name is exported,
    /// and only its transactions are marked as exported.
    pub async fn main_export_new_transactions(&mut self, account_name: Option<&str>) -> Result<()> {
        print_exported_transactions(
            self.mark_new_transactions_as_exported(account_name)?
                .into_iter(),
        )
    }

    fn all_transactions(&self, account_name: Option<&str>) -> Result<Vec<ExportedTransaction<'_>>> {
        self.ensure_account_exists(account_name)?;
        Ok(self
            .db
            .database()
            .bank_connections
            .iter()
            .flat_map(|connection| connection.accounts())
            .filter_map(|(_, account)| account.account.as_ref())
            .filter(|account| is_selected(&account.beancount_account_info, account_name))
            .flat_map(|account| {
                account
                    .transactions
                    .iter_all_sorted_by_date()
                    .map(|(id, transaction)| (&account.beancount_account_info, id, transaction))
            })
            .collect())
    }

    /// Returns the transactions that were new, i.e. the ones that are marked by this call.
    fn mark_new_transactions_as_exported(
        &mut self,
        account_name: Option<&str>,
    ) -> Result<Vec<ExportedTransaction<'_>>> {
        self.ensure_account_exists(account_name)?;
        Ok(self
            .db
            .database_mut()
            .bank_connections
            .iter_mut()
            .flat_map(|connection| connection.accounts_mut())
            .filter_map(|(_, account)| account.account.as_mut())
            .filter(|account| is_selected(&account.beancount_account_info, account_name))
            .flat_map(|account| {
                let account_info = &account.beancount_account_info;
                account
                    .transactions
                    .iter_new_sorted_by_date_mut()
                    .map(move |(id, transaction)| {
                        transaction.mark_as_exported();
                        (account_info, id, &*transaction)
                    })
            })
            .collect())
    }

    fn ensure_account_exists(&self, account_name: Option<&str>) -> Result<()> {
        let Some(account_name) = account_name else {
            return Ok(());
        };
        let mut existing_names: Vec<String> = self
            .db
            .database()
            .bank_connections
            .iter()
            .flat_map(|connection| connection.accounts())
            .filter_map(|(_, account)| account.account.as_ref())
            .map(|account| account.beancount_account_info.beancount_name())
            .collect();
        if !existing_names.iter().any(|name| name == account_name) {
            existing_names.sort();
            bail!(
                "No connected account found with name {account_name}. Connected accounts: {}",
                existing_names.join(", "),
            );
        }
        Ok(())
    }
}

type ExportedTransaction<'a> = (&'a BeancountAccountInfo, &'a TransactionId, &'a Transaction);

/// Without an `account_name`, every account is selected.
fn is_selected(account: &BeancountAccountInfo, account_name: Option<&str>) -> bool {
    account_name.map_or(true, |name| account.beancount_name() == name)
}

const BEANCOUNT_PLAID_KEY_ENV_VAR: &str = "BEANCOUNT_PLAID_KEY";

fn load_or_gen_new_cipher() -> Result<XChaCha20Poly1305Cipher> {
    match load_cipher_from_environment() {
        Ok(cipher) => {
            match prompt_select(
                "Found an encryption key in the BEANCOUNT_PLAID_KEY environment variable. Use it?",
                &["Use the environment variable", "Generate a new key"],
                0,
            )? {
                0 => Ok(cipher),
                1 => Ok(gen_new_cipher()),
                _ => unreachable!(),
            }
        }
        Err(_) => Ok(gen_new_cipher()),
    }
}

fn gen_new_cipher() -> XChaCha20Poly1305Cipher {
    let new_key = XChaCha20Poly1305Cipher::new_key();
    let cipher = XChaCha20Poly1305Cipher::with_key(&new_key);
    println!();
    println!("Generated new encryption key.");
    println!(
        "{}",
        style("Please set this environment variable for future runs:").bold()
    );
    println!(
        "{}",
        style(format!(
            "{}={}",
            BEANCOUNT_PLAID_KEY_ENV_VAR,
            ENCRYPTION_KEY_ENCODER.encode(new_key),
        ))
        .blue()
        .bold()
    );
    println!();
    cipher
}

fn load_cipher_from_environment() -> Result<XChaCha20Poly1305Cipher> {
    let key = match std::env::var(BEANCOUNT_PLAID_KEY_ENV_VAR) {
        Ok(key) => key,
        Err(VarError::NotPresent) => bail!("{BEANCOUNT_PLAID_KEY_ENV_VAR} environment variable not set. Please set it to the encryption key."),
        Err(VarError::NotUnicode(_)) => bail!("{BEANCOUNT_PLAID_KEY_ENV_VAR} environment variable is not valid UTF-8. Please set it to the encryption key."),
    };

    let key = ENCRYPTION_KEY_ENCODER
        .decode(key)
        .with_context(|| format!("Failed to decode {BEANCOUNT_PLAID_KEY_ENV_VAR}"))?;
    if key.len() != XChaCha20Poly1305::key_size() {
        bail!(
            "{BEANCOUNT_PLAID_KEY_ENV_VAR} must be {} bytes long",
            XChaCha20Poly1305::key_size(),
        );
    }
    let key = <XChaCha20Poly1305Cipher as Cipher>::EncryptionKey::from_slice(&key);
    Ok(XChaCha20Poly1305Cipher::with_key(key))
}

struct SyncConnectionResult {
    account_results: HashMap<AccountId, SyncAccountResult>,
}

impl SyncConnectionResult {
    pub fn increment_num_added(&mut self, account_id: &AccountId) {
        self.account_results.get_mut(account_id).unwrap().num_added += 1;
    }

    pub fn increment_num_verified(&mut self, account_id: &AccountId) {
        self.account_results
            .get_mut(account_id)
            .unwrap()
            .num_verified += 1;
    }
}

struct SyncAccountResult {
    num_added: u64,
    num_verified: u64,
}

fn find_connection_mut<'a>(
    db: &'a mut DatabaseFile,
    connection_name: &str,
) -> Result<&'a mut BankConnection> {
    db.database_mut()
        .bank_connections
        .iter_mut()
        .find(|c| c.name() == connection_name)
        .ok_or_else(|| anyhow!("No connection found with name {connection_name}"))
}

/// Show the accounts that Plaid returns for this connection and ask whether to add those that
/// aren't in the database yet.
async fn add_new_accounts(
    plaid_api: &plaid_api::Plaid,
    connection: &mut BankConnection,
) -> Result<()> {
    let accounts = plaid_api::get_accounts(plaid_api, connection.access_token())
        .await
        .context("Failed to get the accounts of the connection")?
        .collect::<Result<Vec<_>>>()?;

    println!();
    println!("{}", style_header("Accounts shared by the bank:"));
    for (id, account_info) in &accounts {
        println!(
            "• {}",
            describe_shared_account(account_info, connection.account(id))
        );
    }

    let new_accounts = connection.filter_unknown_accounts(accounts);
    println!();
    println!("Found {} new accounts", new_accounts.len());
    for (index, (id, account)) in new_accounts.into_iter().enumerate() {
        let (id, account) = prompt_add_account(index, id, account)?;
        connection.add_account(id, account)?;
    }
    Ok(())
}

/// Describe an account as Plaid returns it now, next to what the database has for the same account ID.
fn describe_shared_account(shared: &PlaidAccountInfo, in_database: Option<&Account>) -> String {
    let status = match in_database {
        None => "new".to_string(),
        Some(account) if account.plaid_account_info == *shared => "in the database".to_string(),
        Some(account) => format!(
            "in the database as: {}",
            describe_account_info(&account.plaid_account_info)
        ),
    };
    format!("{}: {status}", describe_account_info(shared))
}

fn describe_account_info(info: &PlaidAccountInfo) -> String {
    format!(
        "{} ***{} ({} / {})",
        info.name,
        info.mask.as_deref().unwrap_or("?"),
        info.type_,
        info.subtype.as_deref().unwrap_or("?")
    )
}

fn prompt_add_account(
    index: usize,
    account_id: AccountId,
    plaid_account_info: PlaidAccountInfo,
) -> Result<(AccountId, Account)> {
    print_found_account(index, &plaid_account_info);
    println!();
    let prompt = "Add account";
    if terminal::prompt_yes_no(&prompt)? {
        let beancount_account_info = prompt_beancount_account_info()?;
        Ok((
            account_id,
            Account::new_connected(plaid_account_info, beancount_account_info),
        ))
    } else {
        Ok((account_id, Account::new_unconnected(plaid_account_info)))
    }
}

fn print_found_account(index: usize, plaid_account_info: &PlaidAccountInfo) {
    println!();
    println!("{}", style_header(&format!("Account {}:", index + 1)));
    print!("{}", style("Account name: ").bold());
    print!("{}", style(&plaid_account_info.name).magenta());
    if let Some(official_name) = &plaid_account_info.official_name {
        if *official_name != plaid_account_info.name {
            print!(" ({})", style(official_name).magenta());
        }
    }
    println!();
    if let Some(mask) = &plaid_account_info.mask {
        print!("{}", style("Account number: ").bold());
        println!("{}", style_mask(mask));
    }
    print!("{}", style("Type: ").bold());
    print!("{}", style(&plaid_account_info.type_).cyan());
    if let Some(subtype) = &plaid_account_info.subtype {
        println!(" / {}", style(subtype).cyan());
    }
}

fn prompt_beancount_account_info() -> Result<BeancountAccountInfo> {
    const PROMPT: &str = "Beancount account name";
    let mut name = terminal::prompt(PROMPT)?;
    loop {
        match parse_beancount_account_name(&name) {
            Ok(info) => return Ok(info),
            Err(err) => {
                println!("{}", style(err).red().bold());
                name = terminal::prompt(PROMPT)?;
            }
        }
    }
}

fn parse_beancount_account_name(name: &str) -> Result<BeancountAccountInfo, &'static str> {
    let mut parts = name.split(':');
    let ty = parts
        .next()
        .expect("There should always be at least one part to the split");
    let ty = match ty {
        "Assets" => AccountType::Assets,
        "Liabilities" => AccountType::Liabilities,
        "Equity" => AccountType::Equity,
        "Income" => AccountType::Income,
        "Expenses" => AccountType::Expenses,
        _ => return Err(
            "Account must start with one of: Assets:, Liabilities:, Equity:, Income:, Expenses:",
        ),
    };
    Ok(BeancountAccountInfo {
        ty,
        name_parts: parts.map(|v| v.to_string()).collect(),
    })
}

fn print_accounts<'a, 'b>(
    printer: &BulletPointPrinter<impl LineWriter + Clone>,
    accounts: impl Iterator<Item = (&'a AccountId, &'b Account)>,
) {
    for account in accounts {
        printer.print_item(style_account(account.1));
    }
}

fn print_connection(
    printer: &BulletPointPrinter<impl LineWriter + Clone>,
    connection: &BankConnection,
) {
    printer.print_item(style_connection(connection));
    print_accounts(&printer.indent(), connection.accounts());
}

fn print_transaction(
    printer: &BulletPointPrinter<impl LineWriter + Clone>,
    transaction: &Transaction,
) {
    let transaction_description = transaction
        .transaction
        .original_description
        .as_ref()
        .map(|desc| format!(" \"{desc}\""))
        .unwrap_or_else(|| "".to_string());
    let merchant_name = transaction
        .transaction
        .merchant_name
        .as_ref()
        .map(|name| format!(" {name}"))
        .unwrap_or_else(|| "".to_string());
    let category = transaction
        .transaction
        .category
        .as_ref()
        .map(|cat| format!(" [{}.{}]", cat.primary, cat.detailed))
        .unwrap_or_else(|| "".to_string());
    let date = if let Some(authorized_date) = transaction.transaction.authorized_date {
        if authorized_date != transaction.transaction.posted_date {
            format!(
                "{} (posted: {})",
                authorized_date.format("%Y-%m-%d"),
                transaction.transaction.posted_date.format("%Y-%m-%d")
            )
        } else {
            transaction
                .transaction
                .posted_date
                .format("%Y-%m-%d")
                .to_string()
        }
    } else {
        transaction
            .transaction
            .posted_date
            .format("%Y-%m-%d")
            .to_string()
    };
    printer.print_item(style_transaction(&format!(
        "{} {}{}{}{} {}",
        pad_str(&style_date(&date).to_string(), 10, Alignment::Left, None),
        pad_str(
            &style_amount(&transaction.transaction.amount).to_string(),
            15,
            Alignment::Right,
            None
        ),
        style_transaction_description(&transaction_description),
        style_merchant_name(&merchant_name),
        style_category(&category),
        if transaction.already_exported {
            style("[exported]").dim()
        } else {
            style("[new]").dim()
        },
    )));
    let printer = printer.indent();
    if let Some(location) = &transaction.transaction.location {
        if location != "{}" {
            printer.print_item(style(format!("Location: {}", location)).dim());
        }
    }
    if let Some(website) = &transaction.transaction.associated_website {
        printer.print_item(style(format!("Website: {}", website)).dim());
    }
    if let Some(check_number) = &transaction.transaction.check_number {
        printer.print_item(style(format!("Check number: {}", check_number)).dim());
    }
}

fn style_header(header: &str) -> StyledObject<&str> {
    style(header).bold().underlined()
}

fn style_connection(connection: &BankConnection) -> StyledObject<&str> {
    style(connection.name()).cyan().bold()
}

fn style_account(account: &Account) -> StyledObject<String> {
    let mut account_info = account.plaid_account_info.name.clone();
    if let Some(mask) = &account.plaid_account_info.mask {
        account_info.push_str(" ");
        account_info.push_str(&style_mask(&mask).to_string());
    }
    if let Some(connected_account) = &account.account {
        style(format!(
            "{} {}",
            account_info,
            style(format!(
                "[{}]",
                connected_account.beancount_account_info.beancount_name()
            ))
            .italic(),
        ))
        .magenta()
    } else {
        style(format!(
            "{} {}",
            account_info,
            style(format!("[account not connected]")).italic(),
        ))
        .magenta()
        .strikethrough()
    }
}

fn style_transaction(transaction: &str) -> StyledObject<&str> {
    style(transaction).italic()
}

fn style_date(date: &str) -> StyledObject<&str> {
    style(date)
}

fn style_amount(amount: &Amount) -> StyledObject<String> {
    let result = style(format!(
        "{} {}",
        amount.amount,
        amount.iso_currency_code.as_deref().unwrap_or("???")
    ))
    .bold();
    if amount.amount < Decimal::ZERO {
        result.red()
    } else {
        result.green()
    }
}

fn style_transaction_description(description: &str) -> StyledObject<&str> {
    style(description).blue()
}

fn style_merchant_name(merchant_name: &str) -> StyledObject<&str> {
    style(merchant_name).yellow()
}

fn style_category(category: &str) -> StyledObject<&str> {
    style(category).magenta()
}

fn style_mask(mask: &str) -> StyledObject<String> {
    style(format!("***{mask}")).italic()
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use clap::Parser as _;

    use super::*;
    use crate::db::{AccessToken, TransactionInfo};

    const SAVINGS: &str = "Assets:Bank:Savings";
    const CHECKING: &str = "Assets:Bank:Checking";
    const CARD: &str = "Liabilities:CreditCard";

    fn cli(bank_connections: Vec<BankConnection>) -> Cli {
        let mut db = DatabaseV2::new(DbPlaidAuth::new("client-id".into(), "secret".into()));
        db.bank_connections = bank_connections;
        Cli::_new(DatabaseFile::new(
            db,
            PathBuf::from("/nonexistent/test.db"),
            XChaCha20Poly1305Cipher::with_key(&XChaCha20Poly1305Cipher::new_key()),
        ))
    }

    fn plaid_account_info(name: &str) -> PlaidAccountInfo {
        PlaidAccountInfo {
            name: name.to_string(),
            official_name: None,
            mask: None,
            type_: "account-type".to_string(),
            subtype: None,
        }
    }

    fn transaction(day: u32, already_exported: bool) -> Transaction {
        let mut transaction = Transaction::new(TransactionInfo {
            posted_date: NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
            authorized_date: None,
            category: None,
            amount: Amount {
                amount: Decimal::ONE,
                iso_currency_code: Some("USD".to_string()),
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
        transaction
    }

    /// An account with one transaction that was already exported and two new ones.
    /// The IDs of the transactions are `{beancount_name}/old`, `/new1` and `/new2`.
    fn connected_account(beancount_name: &str) -> (AccountId, Account) {
        let mut account = Account::new_connected(
            plaid_account_info(beancount_name),
            parse_beancount_account_name(beancount_name).unwrap(),
        );
        for (id, transaction) in [
            ("new2", transaction(3, false)),
            ("old", transaction(1, true)),
            ("new1", transaction(2, false)),
        ] {
            let result = account.account.as_mut().unwrap().add_or_verify_transaction(
                TransactionId(format!("{beancount_name}/{id}")),
                transaction,
            );
            assert!(matches!(result, AddOrVerifyResult::Added));
        }
        (AccountId::new(beancount_name.to_string()), account)
    }

    /// Savings and checking share a connection, the card is in a second one. There is also an
    /// account that is not connected.
    fn cli_with_three_accounts() -> Cli {
        cli(vec![
            BankConnection::new(
                "bank".to_string(),
                AccessToken::new("token-1".to_string()),
                HashMap::from([
                    connected_account(SAVINGS),
                    connected_account(CHECKING),
                    (
                        AccountId::new("unconnected".to_string()),
                        Account::new_unconnected(plaid_account_info("Unconnected")),
                    ),
                ]),
            ),
            BankConnection::new(
                "card".to_string(),
                AccessToken::new("token-2".to_string()),
                HashMap::from([connected_account(CARD)]),
            ),
        ])
    }

    /// Only sorts by account, so that tests notice a wrong order inside of an account. The order
    /// of the accounts themselves is random because they're stored in a [HashMap].
    fn ids(mut transactions: Vec<ExportedTransaction<'_>>) -> Vec<String> {
        transactions.sort_by_key(|(account, _, _)| account.beancount_name());
        transactions
            .into_iter()
            .map(|(_, id, _)| id.0.clone())
            .collect()
    }

    fn ids_not_marked_as_exported(cli: &Cli) -> Vec<String> {
        let mut transactions = cli.all_transactions(None).unwrap();
        transactions.retain(|(_, _, transaction)| !transaction.already_exported);
        ids(transactions)
    }

    #[test]
    fn export_all_without_account_exports_every_account() {
        let cli = cli_with_three_accounts();

        assert_eq!(
            vec![
                "Assets:Bank:Checking/old",
                "Assets:Bank:Checking/new1",
                "Assets:Bank:Checking/new2",
                "Assets:Bank:Savings/old",
                "Assets:Bank:Savings/new1",
                "Assets:Bank:Savings/new2",
                "Liabilities:CreditCard/old",
                "Liabilities:CreditCard/new1",
                "Liabilities:CreditCard/new2",
            ],
            ids(cli.all_transactions(None).unwrap()),
        );
    }

    #[test]
    fn export_all_with_account_exports_only_that_account() {
        let cli = cli_with_three_accounts();

        assert_eq!(
            vec![
                "Assets:Bank:Savings/old",
                "Assets:Bank:Savings/new1",
                "Assets:Bank:Savings/new2",
            ],
            ids(cli.all_transactions(Some(SAVINGS)).unwrap()),
        );
    }

    #[test]
    fn export_new_without_account_exports_and_marks_every_account() {
        let mut cli = cli_with_three_accounts();

        assert_eq!(
            vec![
                "Assets:Bank:Checking/new1",
                "Assets:Bank:Checking/new2",
                "Assets:Bank:Savings/new1",
                "Assets:Bank:Savings/new2",
                "Liabilities:CreditCard/new1",
                "Liabilities:CreditCard/new2",
            ],
            ids(cli.mark_new_transactions_as_exported(None).unwrap()),
        );
        assert!(ids_not_marked_as_exported(&cli).is_empty());
    }

    #[test]
    fn export_new_with_account_exports_and_marks_only_that_account() {
        let mut cli = cli_with_three_accounts();

        assert_eq!(
            vec!["Assets:Bank:Savings/new1", "Assets:Bank:Savings/new2"],
            ids(cli
                .mark_new_transactions_as_exported(Some(SAVINGS))
                .unwrap()),
        );
        assert_eq!(
            vec![
                // Same connection
                "Assets:Bank:Checking/new1",
                "Assets:Bank:Checking/new2",
                // Other connection
                "Liabilities:CreditCard/new1",
                "Liabilities:CreditCard/new2",
            ],
            ids_not_marked_as_exported(&cli),
        );
    }

    #[test]
    fn export_new_one_account_after_the_other() {
        let mut cli = cli_with_three_accounts();

        cli.mark_new_transactions_as_exported(Some(SAVINGS))
            .unwrap();

        // Exporting the same account again finds nothing new
        assert!(cli
            .mark_new_transactions_as_exported(Some(SAVINGS))
            .unwrap()
            .is_empty());
        // The other accounts are still exported completely
        assert_eq!(
            vec![
                "Assets:Bank:Checking/new1",
                "Assets:Bank:Checking/new2",
                "Liabilities:CreditCard/new1",
                "Liabilities:CreditCard/new2",
            ],
            ids(cli.mark_new_transactions_as_exported(None).unwrap()),
        );
    }

    #[tokio::test]
    async fn export_with_unknown_account_fails_and_marks_nothing() {
        let mut cli = cli_with_three_accounts();
        let not_marked_before = ids_not_marked_as_exported(&cli);

        // Only the full name matches, not a part of it
        for name in ["Assets:Bank", "Savings", "Unconnected", ""] {
            let expected = format!(
                "No connected account found with name {name}. Connected accounts: \
                 Assets:Bank:Checking, Assets:Bank:Savings, Liabilities:CreditCard",
            );
            let error = cli
                .main_export_all_transactions(Some(name))
                .await
                .unwrap_err();
            assert_eq!(expected, error.to_string());
            let error = cli
                .main_export_new_transactions(Some(name))
                .await
                .unwrap_err();
            assert_eq!(expected, error.to_string());
        }

        assert_eq!(not_marked_before, ids_not_marked_as_exported(&cli));
    }

    fn parse(args: &[&str]) -> Command {
        Args::try_parse_from(
            ["beancount-import-plaid", "--db-path=test.db"]
                .iter()
                .chain(args),
        )
        .unwrap()
        .command
    }

    #[test]
    fn parse_account_option() {
        assert!(matches!(
            parse(&["export-all"]),
            Command::ExportAll { account: None }
        ));
        assert!(matches!(
            parse(&["export-new"]),
            Command::ExportNew { account: None }
        ));
        assert!(matches!(
            parse(&["export-all", "--account", SAVINGS]),
            Command::ExportAll { account: Some(account) } if account == SAVINGS
        ));
        assert!(matches!(
            parse(&["export-new", "--account", SAVINGS]),
            Command::ExportNew { account: Some(account) } if account == SAVINGS
        ));
    }

    #[test]
    fn parse_add_accounts_option() {
        assert!(matches!(
            parse(&["renew-connection", "--connection-name", "my-bank"]),
            Command::RenewConnection { add_accounts: false, connection_name } if connection_name == "my-bank"
        ));
        assert!(matches!(
            parse(&["renew-connection", "--connection-name", "my-bank", "--add-accounts"]),
            Command::RenewConnection { add_accounts: true, connection_name } if connection_name == "my-bank"
        ));
    }

    #[test]
    fn describe_shared_account_compares_with_the_database() {
        let account_info = |name: &str, mask: &str| PlaidAccountInfo {
            mask: Some(mask.to_string()),
            subtype: Some("subtype".to_string()),
            ..plaid_account_info(name)
        };
        let checking = account_info("Checking", "1");
        let card = Account::new_unconnected(account_info("Card", "2"));

        assert_eq!(
            "Checking ***1 (account-type / subtype): new",
            describe_shared_account(&checking, None)
        );
        assert_eq!(
            "Checking ***1 (account-type / subtype): in the database",
            describe_shared_account(&checking, Some(&Account::new_unconnected(checking.clone())))
        );
        assert_eq!(
            "Checking ***1 (account-type / subtype): in the database as: Card ***2 (account-type / subtype)",
            describe_shared_account(&checking, Some(&card))
        );
    }

    #[tokio::test]
    async fn add_accounts_with_unknown_name() {
        let error = cli(vec![]).main_add_accounts("my-bank").await.unwrap_err();

        assert_eq!("No connection found with name my-bank", error.to_string());
    }

    #[tokio::test]
    async fn relink_connection_with_unknown_name() {
        let error = cli(vec![])
            .main_relink_connection("my-bank")
            .await
            .unwrap_err();

        assert_eq!("No connection found with name my-bank", error.to_string());
    }

    #[tokio::test]
    async fn relink_connection_refuses_if_transactions_were_exported() {
        let mut cli = cli_with_three_accounts();

        let error = cli.main_relink_connection("bank").await.unwrap_err();

        assert!(error.to_string().contains("already exported"), "{error}");
        assert_eq!(
            "token-1",
            cli.db.database().bank_connections[0].access_token().get()
        );
    }

    #[tokio::test]
    async fn renew_connection_with_unknown_name() {
        let mut cli = cli(vec![]);

        let error = cli
            .main_renew_connection("my-bank", false)
            .await
            .unwrap_err();

        assert_eq!("No connection found with name my-bank", error.to_string());
    }
}
