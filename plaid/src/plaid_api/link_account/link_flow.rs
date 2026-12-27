use anyhow::Result;
use plaid::{
    model::{LinkTokenCreateRequestUpdate, LinkTokenCreateRequestUser, LinkTokenTransactions},
    request::{LinkTokenCreateRequest, LinkTokenCreateRequired},
    FluentRequest,
};

use crate::{db::AccessToken, plaid_api::Plaid};

use super::{
    link_http_server,
    tokens::{LinkToken, PublicToken},
};

const CLIENT_NAME: &str = "beancount-plaid";
const COUNTRY_CODES: &[&str] = &["US"];
const LANGUAGE: &str = "en";
const USER_ID: &str = "user-id";
const PRODUCTS: &[&str] = &["transactions"];

/// Link a new account and return the access token. This will launch an in-browser account linking flow with Plaid's UI
pub async fn link_new_account(client: &Plaid) -> Result<AccessToken> {
    log::info!("Requesting link token...");
    let link_token: LinkToken = link_token_create(client).await?;
    log::info!("Requesting link token...done");

    log::info!("Initiating link flow...");
    let public_token = link_http_server::link_in_browser(link_token).await?;
    log::info!("Initiating link flow...done");

    log::info!("Requesting access token...");
    let access_token = exchange_public_token(client, public_token).await?;
    log::info!("Requesting access token...done");
    Ok(access_token)
}

/// Renew the bank sign-in of an already linked account. This will launch an in-browser flow with Plaid's UI,
/// using Plaid Link's update mode, see https://plaid.com/docs/link/update-mode/
/// The existing access token stays valid and doesn't change.
/// With `add_accounts`, the user can select additional accounts to share.
pub async fn renew_account(
    client: &Plaid,
    access_token: &AccessToken,
    add_accounts: bool,
) -> Result<()> {
    log::info!("Requesting link token...");
    let response = renew_link_token_request(client, access_token, add_accounts).await?;
    let link_token = LinkToken(response.link_token);
    log::info!("Requesting link token...done");

    log::info!("Initiating link flow...");
    // Update mode keeps the access token, so the public token must not be exchanged for a new one.
    let _public_token = link_http_server::link_in_browser(link_token).await?;
    log::info!("Initiating link flow...done");
    Ok(())
}

pub async fn link_token_create(client: &Plaid) -> Result<LinkToken> {
    let response = link_token_request(client)
        .products(PRODUCTS)
        .transactions(LinkTokenTransactions {
            days_requested: Some(730), // Ask for access to 730 days of transaction history. This is the maximum allowed by the Plaid API.
        })
        .await?;
    Ok(LinkToken(response.link_token))
}

/// Update mode requires an access token and doesn't allow products or product specific parameters like `transactions`.
fn renew_link_token_request<'a>(
    client: &'a Plaid,
    access_token: &AccessToken,
    add_accounts: bool,
) -> FluentRequest<'a, LinkTokenCreateRequest> {
    let request = link_token_request(client).access_token(access_token.get());
    if add_accounts {
        // Without this, accounts that the user newly selects may not be added to the connection.
        request.update(LinkTokenCreateRequestUpdate {
            account_selection_enabled: Some(true),
        })
    } else {
        request
    }
}

fn link_token_request(client: &Plaid) -> FluentRequest<'_, LinkTokenCreateRequest> {
    client.client().link_token_create(LinkTokenCreateRequired {
        client_name: CLIENT_NAME,
        country_codes: COUNTRY_CODES,
        language: LANGUAGE,
        user: LinkTokenCreateRequestUser {
            client_user_id: USER_ID.to_string(),
            ..Default::default()
        },
    })
}

async fn exchange_public_token(client: &Plaid, public_token: PublicToken) -> Result<AccessToken> {
    let response = client
        .client()
        .item_public_token_exchange(&public_token.0)
        .await?;
    Ok(AccessToken::new(response.access_token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plaid::PlaidAuth;

    fn renew_request(add_accounts: bool) -> LinkTokenCreateRequest {
        let client = Plaid::new(PlaidAuth::ClientId {
            client_id: "client-id".to_string(),
            secret: "secret".to_string(),
            plaid_version: "version".to_string(),
        });
        let access_token = AccessToken::new("my-access-token".to_string());
        renew_link_token_request(&client, &access_token, add_accounts).params
    }

    #[test]
    fn renew_request_uses_update_mode() {
        let request = renew_request(false);

        assert_eq!(Some("my-access-token"), request.access_token.as_deref());
        assert!(request.products.is_none());
        assert!(request.transactions.is_none());
        assert!(request.update.is_none());
    }

    #[test]
    fn renew_request_with_add_accounts_enables_account_selection() {
        let request = renew_request(true);

        assert_eq!(Some("my-access-token"), request.access_token.as_deref());
        assert_eq!(
            Some(true),
            request.update.unwrap().account_selection_enabled
        );
    }
}
