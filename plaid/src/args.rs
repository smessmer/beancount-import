use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// Download transactions from Plaid and export them to Beancount.
#[derive(Parser, Debug)]
pub struct Args {
    #[clap(subcommand)]
    pub command: Command,

    /// Path to the database file
    #[clap(long)]
    pub db_path: PathBuf,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a new database file in the local directory
    Init,

    /// Add a bank connection to the database
    AddConnection,

    /// List all bank connections in the database
    ListConnections,

    /// Remove a bank connection from the database
    RemoveConnection {
        #[clap(short, long)]
        connection_name: String,
    },

    /// Sign in at the bank again for an existing connection, for example after
    /// the sign-in expired. This keeps the connection and its transactions.
    /// If the bank shares accounts that aren't in the database yet, it asks
    /// whether to add them.
    RenewConnection {
        #[clap(short, long)]
        connection_name: String,

        /// Let me choose which accounts to share while signing in, to add more
        /// accounts to the connection. Keep the existing accounts selected,
        /// deselected accounts are not shared anymore.
        #[clap(short, long)]
        add_accounts: bool,
    },

    /// Replace the bank sign-in of an existing connection with a completely new
    /// one, for example if the bank doesn't share an account even though it was
    /// selected with `renew-connection --add-accounts`. The connection keeps its
    /// name and its accounts. The transactions of all accounts that the new
    /// sign-in shares are downloaded again with the next `sync`.
    RelinkConnection {
        #[clap(short, long)]
        connection_name: String,
    },

    /// Show which accounts a connection currently shares, and ask whether to add
    /// those that aren't in the database yet. This needs no sign-in at the bank.
    AddAccounts {
        #[clap(short, long)]
        connection_name: String,
    },

    /// Download transactions from plaid and put them in the local database
    Sync,

    /// Print the list of transactions in the database
    ListTransactions,

    /// Export all transactions from the database to a Beancount file
    ExportAll {
        /// Only export this connected account. This is its Beancount account name
        /// as shown by `list-connections`, for example `Assets:Bank:Savings`.
        #[clap(short, long)]
        account: Option<String>,
    },

    /// Export new transactions from the database to a Beancount file,
    /// and mark those transactions as exported so future calls to this
    /// command will not include them.
    ExportNew {
        /// Only export this connected account, and only mark its transactions as
        /// exported. This is its Beancount account name as shown by
        /// `list-connections`, for example `Assets:Bank:Savings`.
        #[clap(short, long)]
        account: Option<String>,
    },
}

pub fn parse() -> Args {
    Args::parse()
}
