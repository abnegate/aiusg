//! Kiro, through the login the Kiro CLI stores.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;

use crate::model::{Account, Provider, Window};
use crate::provider::{Discovered, Fetched, endpoint, nullable, read_json};
use crate::store::Credential;

const USAGE_PATH: &str = "/getUsageLimits";
const TOKEN_PATH: &str = "/token";
const USER_AGENT: &str = concat!("aiusg/", env!("CARGO_PKG_VERSION"));
const DATABASE_ENV: &str = "AIUSG_KIRO_DB";
const DATABASE_DIRECTORY: &str = "kiro-cli";
const DATABASE_FILE: &str = "data.sqlite3";

const TOKEN_KEY: &str = "kirocli:odic:token";
const REGISTRATION_KEY: &str = "kirocli:odic:device-registration";
const PROFILE_KEY: &str = "api.codewhisperer.profile";

const DEFAULT_REGION: &str = "us-east-1";
const BUILDER_ID_START_URL: &str = "https://view.awsapps.com/start";
const BUILDER_ID_LABEL: &str = "builder-id";
const FALLBACK_LABEL: &str = "kiro";
const OVERAGE_ENABLED: &str = "ENABLED";
const OVERAGE_WINDOW: &str = "Overage";
const CREDIT_WINDOW: &str = "Credits";

const REGION: &str = "region";
const PROFILE_ARN: &str = "profile_arn";
const CLIENT_ID: &str = "client_id";
const CLIENT_SECRET: &str = "client_secret";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageLimits {
    #[serde(default)]
    next_date_reset: Option<f64>,
    #[serde(default)]
    subscription_info: Option<Subscription>,
    #[serde(default)]
    overage_configuration: Option<OverageConfiguration>,
    #[serde(default, deserialize_with = "nullable")]
    usage_breakdown_list: Vec<Breakdown>,
    #[cfg(feature = "login")]
    #[serde(default)]
    user_info: Option<UserInfo>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Subscription {
    #[serde(default)]
    subscription_title: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverageConfiguration {
    #[serde(default)]
    overage_status: Option<String>,
}

#[cfg(feature = "login")]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserInfo {
    #[serde(default)]
    email: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Breakdown {
    #[serde(default)]
    display_name_plural: Option<String>,
    #[serde(default)]
    current_usage: Option<f64>,
    #[serde(default)]
    current_usage_with_precision: Option<f64>,
    #[serde(default)]
    usage_limit: Option<f64>,
    #[serde(default)]
    usage_limit_with_precision: Option<f64>,
    #[serde(default)]
    current_overages: Option<f64>,
    #[serde(default)]
    current_overages_with_precision: Option<f64>,
    #[serde(default)]
    overage_cap: Option<f64>,
    #[serde(default)]
    overage_cap_with_precision: Option<f64>,
    #[serde(default)]
    next_date_reset: Option<f64>,
}

fn window(name: &str, used: Option<f64>, limit: Option<f64>) -> Option<Window> {
    let limit = limit.filter(|limit| *limit > 0.0)?;
    let used = used?.max(0.0);

    let mut window = Window::from_count(name, used.round() as u64, limit.round() as u64);
    window.used_percent = Some((used / limit) * 100.0);
    Some(window)
}

fn instant(seconds: Option<f64>) -> Option<DateTime<Utc>> {
    let seconds = seconds.filter(|seconds| *seconds > 0.0)?;
    Utc.timestamp_opt(seconds as i64, 0).single()
}

fn windows(limits: &UsageLimits) -> Vec<Window> {
    let overage = limits
        .overage_configuration
        .as_ref()
        .and_then(|configuration| configuration.overage_status.as_deref())
        == Some(OVERAGE_ENABLED);

    let mut windows = Vec::new();
    for breakdown in &limits.usage_breakdown_list {
        let resets_at = instant(breakdown.next_date_reset.or(limits.next_date_reset));
        let name = breakdown
            .display_name_plural
            .as_deref()
            .unwrap_or(CREDIT_WINDOW);

        let used = breakdown
            .current_usage_with_precision
            .or(breakdown.current_usage);
        let limit = breakdown
            .usage_limit_with_precision
            .or(breakdown.usage_limit);
        let spilled = breakdown
            .current_overages_with_precision
            .or(breakdown.current_overages);
        let cap = breakdown
            .overage_cap_with_precision
            .or(breakdown.overage_cap);
        let spill = window(OVERAGE_WINDOW, spilled, cap).filter(|_| overage);

        let allowance = match (&spill, spilled, cap) {
            (Some(_), Some(spilled), Some(cap)) => window(
                name,
                used.map(|used| used + spilled.max(0.0)),
                limit.map(|limit| limit + cap),
            ),
            _ => window(name, used, limit),
        };
        windows.extend(allowance.map(|window| window.resetting_at(resets_at)));
        windows.extend(spill.map(|window| window.resetting_at(resets_at)));
    }
    windows
}

fn region_of(profile_arn: &str) -> Option<&str> {
    profile_arn
        .split(':')
        .nth(3)
        .filter(|part| !part.is_empty())
}

/// The origin of the Kiro service that [`fetch`] reads `credential` from: the
/// region of its profile, or of its sign-in when it has no profile.
pub fn base(credential: &Credential) -> String {
    let region = credential
        .get(PROFILE_ARN)
        .and_then(region_of)
        .or_else(|| credential.get(REGION))
        .unwrap_or(DEFAULT_REGION);
    format!("https://q.{region}.amazonaws.com")
}

fn token_base(credential: &Credential) -> String {
    let region = credential.get(REGION).unwrap_or(DEFAULT_REGION);
    format!("https://oidc.{region}.amazonaws.com")
}

async fn limits(
    http: &reqwest::Client,
    base: &str,
    credential: &Credential,
    with_email: bool,
) -> Result<UsageLimits> {
    let mut query = Vec::new();
    if let Some(profile) = credential.get(PROFILE_ARN) {
        query.push(("profileArn", profile));
    }
    if with_email {
        query.push(("isEmailRequired", "true"));
    }

    let response = http
        .get(endpoint(base, USAGE_PATH))
        .query(&query)
        .header(
            "Authorization",
            format!("Bearer {}", credential.access_token),
        )
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .send()
        .await
        .context("requesting Kiro usage")?;

    read_json(response, "Kiro usage").await
}

/// Reads the credit usage and plan for `credential` from its own [`base`], as
/// [`fetch_at`] does.
pub async fn fetch(http: &reqwest::Client, credential: &Credential) -> Result<Fetched> {
    fetch_at(http, &base(credential), credential).await
}

/// Reads the credit usage and plan for `credential` from `base`.
///
/// `base` is an origin such as the one [`base`] returns, with or without a
/// trailing slash.
///
/// A refused token is an error that [`is_signed_out`] recognises.
///
/// [`is_signed_out`]: crate::provider::is_signed_out
pub async fn fetch_at(
    http: &reqwest::Client,
    base: &str,
    credential: &Credential,
) -> Result<Fetched> {
    let limits = limits(http, base, credential, false).await?;
    Ok(Fetched {
        plan: plan(&limits),
        windows: windows(&limits),
    })
}

fn plan(limits: &UsageLimits) -> Option<String> {
    limits
        .subscription_info
        .as_ref()?
        .subscription_title
        .clone()
}

/// Takes the login the Kiro CLI is signed in with, labelled by its email.
#[cfg(feature = "login")]
pub async fn login(http: &reqwest::Client) -> Result<Discovered> {
    let found = discover()?
        .into_iter()
        .next()
        .context("sign in with `kiro-cli login` first, then run `aiusg login kiro` again")?;

    let credential = if found.credential.is_expired() {
        renew(http, &token_base(&found.credential), &found.credential).await?
    } else {
        found.credential
    };
    let limits = limits(http, &base(&credential), &credential, true).await?;
    let label = limits
        .user_info
        .as_ref()
        .and_then(|user| user.email.clone())
        .filter(|email| !email.is_empty())
        .unwrap_or(found.account.label);

    Ok(Discovered {
        account: Account::new(Provider::Kiro, label, plan(&limits)),
        credential,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

async fn renew(http: &reqwest::Client, base: &str, credential: &Credential) -> Result<Credential> {
    let (Some(refresh_token), Some(client_id), Some(client_secret)) = (
        credential.refresh_token.as_deref(),
        credential.get(CLIENT_ID),
        credential.get(CLIENT_SECRET),
    ) else {
        bail!("the stored Kiro login holds nothing to renew it with");
    };

    let token: TokenResponse = http
        .post(endpoint(base, TOKEN_PATH))
        .json(&serde_json::json!({
            "clientId": client_id,
            "clientSecret": client_secret,
            "grantType": "refresh_token",
            "refreshToken": refresh_token,
        }))
        .send()
        .await
        .context("refreshing the Kiro token")?
        .error_for_status()
        .context("AWS rejected the refresh token")?
        .json()
        .await
        .context("parsing the refreshed Kiro token")?;

    Ok(Credential {
        access_token: token.access_token,
        refresh_token: token
            .refresh_token
            .or_else(|| credential.refresh_token.clone()),
        expires_at: token
            .expires_in
            .map(|seconds| Utc::now() + chrono::Duration::seconds(seconds)),
        extra: credential.extra.clone(),
    })
}

/// Renews `credential` with AWS, or `None` when it holds nothing to renew it
/// with.
pub async fn refresh(
    http: &reqwest::Client,
    credential: &Credential,
) -> Result<Option<Credential>> {
    if credential.refresh_token.is_none() {
        return Ok(None);
    }
    renew(http, &token_base(credential), credential)
        .await
        .map(Some)
}

#[derive(Debug, Deserialize)]
struct StoredToken {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    start_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StoredRegistration {
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StoredProfile {
    #[serde(default)]
    arn: Option<String>,
}

fn database() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(DATABASE_ENV) {
        return Some(PathBuf::from(path));
    }
    Some(
        dirs::data_local_dir()?
            .join(DATABASE_DIRECTORY)
            .join(DATABASE_FILE),
    )
}

fn label(start_url: Option<&str>) -> String {
    let Some(start_url) = start_url else {
        return FALLBACK_LABEL.to_owned();
    };
    if start_url.trim_end_matches('/') == BUILDER_ID_START_URL {
        return BUILDER_ID_LABEL.to_owned();
    }
    start_url
        .split("://")
        .last()
        .and_then(|rest| rest.split(['.', '/']).next())
        .filter(|directory| !directory.is_empty())
        .unwrap_or(FALLBACK_LABEL)
        .to_owned()
}

/// Finds the Builder ID or IAM Identity Center login the Kiro CLI stored in
/// its database.
pub fn discover() -> Result<Vec<Discovered>> {
    match database().filter(|path| path.exists()) {
        Some(path) => stored(&path),
        None => Ok(Vec::new()),
    }
}

fn stored(path: &Path) -> Result<Vec<Discovered>> {
    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening {}", path.display()))?;

    let read = |table: &str, key: &str| -> Option<String> {
        connection
            .query_row(
                &format!("select value from {table} where key = ?1"),
                [key],
                |row| {
                    row.get::<_, String>(0).or_else(|_| {
                        row.get::<_, Vec<u8>>(0)
                            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    })
                },
            )
            .ok()
            .filter(|value| !value.is_empty())
    };

    let Some(raw) = read("auth_kv", TOKEN_KEY) else {
        return Ok(Vec::new());
    };
    let token: StoredToken = serde_json::from_str(&raw)
        .with_context(|| format!("parsing the Kiro login in {}", path.display()))?;
    if token.access_token.is_empty() {
        return Ok(Vec::new());
    }

    let registration: StoredRegistration = read("auth_kv", REGISTRATION_KEY)
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let profile: StoredProfile = read("state", PROFILE_KEY)
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();

    let account = Account::new(Provider::Kiro, label(token.start_url.as_deref()), None);
    let mut credential = Credential {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at: token.expires_at,
        extra: Default::default(),
    };
    for (key, value) in [
        (REGION, token.region),
        (PROFILE_ARN, profile.arn),
        (CLIENT_ID, registration.client_id),
        (CLIENT_SECRET, registration.client_secret),
    ] {
        if let Some(value) = value {
            credential = credential.with(key, value);
        }
    }

    Ok(vec![Discovered {
        account,
        credential,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = r#"{"daysUntilReset":0,"limits":[],"nextDateReset":1.7987616E9,"overageConfiguration":{"overageLimit":null,"overageStatus":"DISABLED"},"subscriptionInfo":{"overageCapability":"OVERAGE_CAPABLE","subscriptionManagementTarget":"MANAGE","subscriptionTitle":"KIRO PRO+","type":"Q_DEVELOPER_STANDALONE_PRO_PLUS","upgradeCapability":"UPGRADE_INCAPABLE"},"totalUsage":null,"usageBreakdown":null,"usageBreakdownList":[{"addOnMetadata":null,"bonuses":[],"currency":"USD","currentOverages":0,"currentOveragesWithPrecision":0.0,"currentUsage":0,"currentUsageWithPrecision":0.13,"dimensionType":null,"displayName":"Credit","displayNamePlural":"Credits","freeTrialInfo":null,"nextDateReset":1.7987616E9,"overageCap":2500,"overageCapWithPrecision":2500.0,"overageCharges":0.0,"overageCredits":[],"overageRate":0.04,"resourceType":"CREDIT","unit":"INVOCATIONS","usageLimit":2000,"usageLimitWithPrecision":2000.0}],"userInfo":{"email":null,"userId":"d-1234567890.user"}}"#;

    fn parsed(payload: &str) -> UsageLimits {
        serde_json::from_str(payload).expect("payload should parse")
    }

    #[test]
    fn maps_the_live_limits() {
        let limits = parsed(LIVE);
        assert_eq!(plan(&limits).as_deref(), Some("KIRO PRO+"));

        let windows = windows(&limits);
        assert_eq!(windows.len(), 1, "disabled overage must not render");
        assert_eq!(windows[0].name, "Credits");
        assert_eq!(windows[0].limit, Some(2000));
        assert_eq!(windows[0].used, Some(0), "0.13 credits rounds to none");
        assert_eq!(
            windows[0].used_percent,
            Some(0.13 / 2000.0 * 100.0),
            "the percentage keeps the precision the count drops"
        );
        assert_eq!(
            windows[0].resets_at,
            Utc.timestamp_opt(1_798_761_600, 0).single(),
            "reset comes from nextDateReset in epoch seconds"
        );
    }

    #[test]
    fn enabled_overage_renders_its_own_window() {
        let limits = parsed(
            r#"{"nextDateReset":1.7987616E9,"overageConfiguration":{"overageStatus":"ENABLED"},"usageBreakdownList":[{"displayNamePlural":"Credits","currentUsageWithPrecision":2000.0,"usageLimitWithPrecision":2000.0,"currentOveragesWithPrecision":125.5,"overageCapWithPrecision":2500.0}]}"#,
        );
        let windows = windows(&limits);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, Some(2125.5 / 4500.0 * 100.0));
        assert_eq!(windows[1].name, OVERAGE_WINDOW);
        assert_eq!(windows[1].used_percent, Some(125.5 / 2500.0 * 100.0));
        assert!(
            windows[1].resets_at.is_some(),
            "a breakdown without its own reset takes the account's"
        );
    }

    #[test]
    fn spent_credits_read_as_exhausted_once_overage_is_off_or_spent() {
        for payload in [
            r#"{"overageConfiguration":{"overageStatus":"DISABLED"},"usageBreakdownList":[{"currentUsageWithPrecision":2000.0,"usageLimitWithPrecision":2000.0,"currentOveragesWithPrecision":0.0,"overageCapWithPrecision":2500.0}]}"#,
            r#"{"overageConfiguration":{"overageStatus":"ENABLED"},"usageBreakdownList":[{"currentUsageWithPrecision":2000.0,"usageLimitWithPrecision":2000.0,"currentOveragesWithPrecision":2500.0,"overageCapWithPrecision":2500.0}]}"#,
        ] {
            assert!(windows(&parsed(payload))[0].is_exhausted(), "for {payload}");
        }
    }

    #[test]
    fn whole_counts_stand_in_when_the_precise_ones_are_missing() {
        let limits = parsed(r#"{"usageBreakdownList":[{"currentUsage":25,"usageLimit":50}]}"#);
        let windows = windows(&limits);
        assert_eq!(windows[0].name, CREDIT_WINDOW);
        assert_eq!(windows[0].used_percent, Some(50.0));
        assert!(windows[0].resets_at.is_none());
    }

    #[test]
    fn a_missing_or_zero_limit_reports_no_window() {
        for payload in [
            r#"{"usageBreakdownList":null}"#,
            r#"{"usageBreakdownList":[{"currentUsage":3}]}"#,
            r#"{"usageBreakdownList":[{"currentUsage":3,"usageLimit":0}]}"#,
        ] {
            assert!(windows(&parsed(payload)).is_empty(), "for {payload}");
        }
    }

    #[test]
    fn usage_is_read_from_the_region_of_the_profile() {
        let credential = Credential::bearer("token").with(REGION, "us-west-2").with(
            PROFILE_ARN,
            "arn:aws:codewhisperer:eu-central-1:123456789012:profile/ABC",
        );
        assert_eq!(base(&credential), "https://q.eu-central-1.amazonaws.com");
        assert_eq!(
            token_base(&credential),
            "https://oidc.us-west-2.amazonaws.com",
            "the token is renewed where the sign-in happened"
        );
        assert_eq!(
            base(&Credential::bearer("token")),
            "https://q.us-east-1.amazonaws.com",
            "a Builder ID login has no profile"
        );
    }

    #[test]
    fn an_import_is_labelled_by_where_it_signed_in() {
        assert_eq!(
            label(Some("https://d-1234567890.awsapps.com/start")),
            "d-1234567890"
        );
        assert_eq!(label(Some("https://view.awsapps.com/start")), "builder-id");
        assert_eq!(label(None), "kiro");
    }

    #[test]
    fn discovers_the_login_the_cli_stored() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(DATABASE_FILE);
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
                create table auth_kv (key text primary key, value text);
                create table state (key text primary key, value blob);
                insert into auth_kv values ('kirocli:odic:token', '{"access_token":"access","expires_at":"2026-12-18T09:22:35.616006Z","refresh_token":"refresh","region":"us-east-1","start_url":"https://d-1234567890.awsapps.com/start","oauth_flow":"PKCE","scopes":["codewhisperer:completions"]}');
                insert into auth_kv values ('kirocli:odic:device-registration', '{"client_id":"client","client_secret":"secret","client_secret_expires_at":"2027-03-18T08:22:28Z","region":"us-east-1"}');
                insert into state values ('api.codewhisperer.profile', cast('{"arn":"arn:aws:codewhisperer:us-east-1:123456789012:profile/ABC","profile_name":"KiroProfile-us-east-1"}' as blob));
                "#,
            )
            .unwrap();
        drop(connection);

        let found = stored(&path).unwrap();

        assert_eq!(found.len(), 1);
        let discovered = &found[0];
        assert_eq!(discovered.account.id.as_str(), "kiro:d-1234567890");
        assert_eq!(discovered.credential.access_token, "access");
        assert_eq!(
            discovered.credential.refresh_token.as_deref(),
            Some("refresh")
        );
        assert_eq!(
            discovered.credential.expires_at,
            DateTime::parse_from_rfc3339("2026-12-18T09:22:35.616006Z")
                .ok()
                .map(|at| at.with_timezone(&Utc))
        );
        assert_eq!(discovered.credential.get(CLIENT_ID), Some("client"));
        assert_eq!(discovered.credential.get(CLIENT_SECRET), Some("secret"));
        assert_eq!(
            discovered.credential.get(PROFILE_ARN),
            Some("arn:aws:codewhisperer:us-east-1:123456789012:profile/ABC"),
            "the profile is stored as a blob"
        );
    }
}
