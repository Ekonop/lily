use std::{future::Future, time::Duration};

use serde_json::Value;

use super::{
    Account, AccountChannel, Api, Result, SignedInAccount, err,
    innertube::{Error, REMIX, WEB, answered_signed_out, is_page_id, masks},
};

impl Api {
    /// What was cached for the account asked as before.
    pub(super) fn clear_account_caches(&self) {
        self.home_prefetch.clear();
        self.cache.clear();
        super::forget_tracking();
    }

    /// Signs in with a `Cookie` header's value or a Netscape cookie file.
    pub async fn sign_in(&self, cookie: &str) -> Result<()> {
        self.tube.sign_in(cookie).await.map_err(err)?;
        self.clear_account_caches();
        Ok(())
    }

    /// Signs out of `id` should it still be active, returning the new revision.
    pub async fn sign_out_id(&self, id: u64) -> Option<u64> {
        let rev = self.tube.sign_out_id(id).await?;
        self.clear_account_caches();
        Some(rev)
    }

    /// The guide has the current picture, while the account menu can keep
    /// serving the one before a change, so the menu's is only a fallback.
    pub async fn account(&self) -> Result<Option<Account>> {
        if !self.has_cookie() {
            return Ok(None);
        }
        let guide_query = self
            .user_query()
            .no_session_watch()
            .field_mask(masks::GUIDE_PHOTO);
        let menu_query = self.user_query().field_mask(masks::ACCOUNT_MENU);
        let (guide, menu) = tokio::join!(
            guide_query.post_as(WEB, "guide", serde_json::json!({})),
            menu_query.post_as(REMIX, "account/account_menu", serde_json::json!({})),
        );
        let guide_photo = match guide {
            Ok(body) => {
                let photo = guide_photo(&body);
                if photo.is_none() {
                    log::debug!("the guide has no account picture");
                }
                photo
            }
            Err(e) => {
                log::debug!("the guide failed: {e}");
                None
            }
        };
        let menu = menu.map_err(err)?;
        Ok(parse_account(&menu, guide_photo))
    }

    /// The channels the active Google login can act as.
    pub async fn channels(&self) -> Result<Vec<AccountChannel>> {
        if !self.has_cookie() {
            return Ok(Vec::new());
        }
        let json = self
            .user_query()
            .no_session_watch()
            .field_mask(masks::ACCOUNTS_LIST)
            .post_as(
                WEB,
                "account/accounts_list",
                serde_json::json!({
                    "requestType": "ACCOUNTS_LIST_REQUEST_TYPE_CHANNEL_SWITCHER",
                    "callCircumstance": "SWITCHING_USERS_FULL",
                }),
            )
            .await
            .map_err(err)?;
        Ok(parse_channels(&json))
    }

    pub fn store_revision(&self) -> u64 {
        self.tube.store_revision()
    }

    pub fn active_account_id(&self) -> Option<u64> {
        self.tube.active_id()
    }

    pub fn active_account(&self) -> Option<Account> {
        self.tube.active_account()
    }

    /// The active login's ID and channel.
    pub fn active_identity(&self) -> Option<(u64, Option<String>)> {
        self.tube.active_identity()
    }

    /// The active login's ID, channel and saved details, with an `Api` pinned to it.
    pub fn active_snapshot(&self) -> Option<super::innertube::ActiveSnapshot<Self>> {
        let (id, page, account, pin) = self.tube.active_snapshot()?;
        let pinned = Self {
            pin: Some(pin),
            ..self.clone()
        };
        Some((id, page, account, pinned))
    }

    pub fn accounts(&self) -> Vec<SignedInAccount> {
        self.tube.accounts()
    }

    pub fn is_brand_channel(&self) -> bool {
        self.tube.is_brand_channel()
    }

    pub async fn switch_account(&self, id: u64) -> bool {
        if !self.tube.activate(id).await {
            return false;
        }
        self.clear_account_caches();
        true
    }

    /// Only while inactive, so a switch meanwhile never loses its active login.
    pub async fn remove_inactive_account(&self, id: u64) -> bool {
        self.tube.remove_inactive(id).await
    }

    pub async fn choose_channel(&self, for_id: u64, page: Option<String>) -> bool {
        if !self.tube.choose_page(for_id, page).await {
            return false;
        }
        self.clear_account_caches();
        true
    }

    pub fn remember_account(&self, account: Account, for_id: u64, for_page: Option<&str>) {
        self.tube.remember_account(account, for_id, for_page);
    }

    pub fn renewal_due(&self, every: Duration) -> Duration {
        self.tube.renewal_due(every)
    }

    /// Whether a sign-in cookie is stored, without asking YouTube.
    pub fn has_cookie(&self) -> bool {
        self.tube.has_login()
    }

    /// The stored `Cookie` header, kept current by answers and `rotate_cookies`.
    pub fn cookie(&self) -> Option<String> {
        self.tube.cookie()
    }

    /// Whether the stored sign-in asks as its login's primary identity, as
    /// the Premium path's requests do (`X-Goog-AuthUser: 0`, no page ID).
    pub fn signs_in_as_primary(&self) -> bool {
        self.tube.is_primary()
    }

    /// Asks Google for fresh session cookies, as an open YouTube tab does:
    /// nothing else renews the app's own session. `false` when the stored
    /// login is no longer the one renewed, as after signing out or in meanwhile.
    pub async fn rotate_cookies(&self) -> Result<bool> {
        let Some(cookie) = self.cookie() else {
            return Err("not signed in".into());
        };
        let response = crate::http::client()
            .post(ROTATE_URL)
            .header(
                reqwest::header::USER_AGENT,
                crate::streams::premium::WEB_USER_AGENT,
            )
            .header(reqwest::header::ORIGIN, ROTATE_ORIGIN)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::COOKIE, &cookie)
            .body(ROTATE_BODY)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| err(e.without_url()))?;
        // Only youtube.com may set youtube.com's cookies, should it redirect.
        if !crate::http::within(response.url(), &["youtube.com"]) {
            return Err("the renewal was redirected off youtube.com".into());
        }
        if self.tube.take_cookies(&cookie, response.headers()) {
            log::info!("renewed the sign-in");
        }
        let tube = self.tube.clone();
        let sent = cookie.clone();
        let _ = tokio::task::spawn_blocking(move || {
            tube.note_renewal(&sent);
        })
        .await;
        // A 200 that set nothing new still renews, so the login is compared.
        Ok(same_login(&cookie, self.cookie().as_deref()))
    }

    /// Saves the session's cookie with what responses have changed in it.
    pub fn save_session(&self) {
        self.tube.save();
    }

    /// Waits for YouTube to answer a request sent with the cookie as signed
    /// out, as it does once the session has ended.
    pub async fn sign_in_lost(&self) {
        self.tube.signed_out().await;
    }

    /// Checks the stored cookie via a masked account menu call; `None` if
    /// unreachable or answered in a shape that says neither.
    pub async fn cookie_valid(&self) -> Option<bool> {
        if !self.has_cookie() {
            return Some(false);
        }
        session_validity(|| async {
            self.user_query()
                .no_session_watch()
                .field_mask(masks::SESSION_CHECK)
                .post_as(REMIX, "account/account_menu", serde_json::json!({}))
                .await
        })
        .await
    }
}

async fn session_validity<F, Fut>(fetch: F) -> Option<bool>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = std::result::Result<String, Error>>,
{
    match fetch().await {
        Ok(json) => {
            let valid = signed_in_menu(&json);
            if valid.is_none() {
                log::warn!("could not check the sign-in: YouTube answered in an unexpected shape");
            }
            valid
        }
        Err(Error::Status(401, _)) => Some(false),
        Err(e) => {
            log::warn!("could not check the sign-in: {e}");
            None
        }
    }
}

const ROTATE_URL: &str = "https://accounts.youtube.com/RotateCookies";
/// YouTube calls it from a frame on accounts.youtube.com.
const ROTATE_ORIGIN: &str = "https://accounts.youtube.com";
const ROTATE_BODY: &str = r#"[000,"-0000000000000000000"]"#;

/// Whether the cookie `stored` now signs in as the login `sent` named.
fn same_login(sent: &str, stored: Option<&str>) -> bool {
    use crate::streams::premium::sapisid;
    sapisid(sent).is_some_and(|login| stored.and_then(sapisid) == Some(login))
}

const GUIDE_PHOTO: &str = "/userProfile/accountPhoto/thumbnails";
const MENU_HEADER: &str =
    "/openPopupAction/popup/multiPageMenuRenderer/header/activeAccountHeaderRenderer";

/// Locates `activeAccountHeaderRenderer` across all actions rather than assuming index 0.
fn account_menu_header(response: &Value) -> Option<&Value> {
    response["actions"]
        .as_array()?
        .iter()
        .find_map(|action| action.pointer(MENU_HEADER))
}

/// A text field as `simpleText` or joined `runs`, unless blank.
fn json_text(value: &Value) -> Option<String> {
    if let Some(simple) = value["simpleText"].as_str() {
        return (!simple.trim().is_empty()).then(|| simple.to_owned());
    }
    let runs = value["runs"].as_array()?;
    let joined: String = runs.iter().filter_map(|r| r["text"].as_str()).collect();
    (!joined.trim().is_empty()).then_some(joined)
}

fn account_photo_url(node: &Value) -> Option<String> {
    pick_photo(node.pointer("/accountPhoto/thumbnails")?)
}

/// Whether the account menu answers signed in, by a named account, or signed
/// out, by saying so; `None` for any other answer, which never ends a session.
fn signed_in_menu(json: &str) -> Option<bool> {
    if answered_signed_out(json) {
        return Some(false);
    }
    let response = serde_json::from_str::<Value>(json).ok()?;
    account_menu_header(&response)
        .and_then(|header| json_text(&header["accountName"]))
        .map(|_| true)
}

fn parse_account(json: &str, guide_photo: Option<String>) -> Option<Account> {
    if answered_signed_out(json) {
        return None;
    }
    let response: Value = serde_json::from_str(json).ok()?;
    let header = account_menu_header(&response)?;
    let name = json_text(&header["accountName"])?;
    let handle = json_text(&header["channelHandle"]);
    let photo = guide_photo.or_else(|| account_photo_url(header));
    Some(Account {
        name,
        handle,
        photo,
    })
}

/// Enabled channels with a usable page ID, or none for the login's own.
fn parse_channels(json: &str) -> Vec<AccountChannel> {
    if answered_signed_out(json) {
        return Vec::new();
    }
    let Ok(response) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let mut channels = Vec::new();
    let Some(actions) = response["actions"].as_array() else {
        return channels;
    };
    for action in actions {
        let Some(sections) = action
            .pointer("/getMultiPageMenuAction/menu/multiPageMenuRenderer/sections")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for section in sections {
            let Some(groups) = section
                .pointer("/accountSectionListRenderer/contents")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for group in groups {
                let Some(items) = group
                    .pointer("/accountItemSectionRenderer/contents")
                    .and_then(Value::as_array)
                else {
                    continue;
                };
                for entry in items {
                    let item = &entry["accountItem"];
                    if item["isDisabled"].as_bool() == Some(true) {
                        continue;
                    }
                    let Some(name) = json_text(&item["accountName"]) else {
                        continue;
                    };
                    let page = item
                        .pointer("/serviceEndpoint/selectActiveIdentityEndpoint/supportedTokens")
                        .and_then(Value::as_array)
                        .and_then(|tokens| {
                            tokens.iter().find_map(|token| {
                                token.pointer("/pageIdToken/pageId").and_then(Value::as_str)
                            })
                        });
                    if let Some(id) = page
                        && !is_page_id(id)
                    {
                        continue;
                    }
                    channels.push(AccountChannel {
                        account: Account {
                            name,
                            handle: json_text(&item["channelHandle"]),
                            photo: account_photo_url(item),
                        },
                        page: page.map(str::to_owned),
                    });
                }
            }
        }
    }
    channels
}

fn guide_photo(json: &str) -> Option<String> {
    let response: Value = serde_json::from_str(json).ok()?;
    pick_photo(response.pointer(GUIDE_PHOTO)?)
}

/// The largest profile picture in `thumbnails`, as a JPEG: an animated
/// picture otherwise comes as a GIF, which artwork isn't decoded from.
fn pick_photo(thumbnails: &Value) -> Option<String> {
    let url = thumbnails
        .as_array()?
        .iter()
        .max_by_key(|t| t["width"].as_u64().unwrap_or(0))?["url"]
        .as_str()?;
    Some(if url.contains('=') && !url.ends_with("-rj") {
        format!("{url}-rj")
    } else {
        url.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MENU: &str = r#"{"actions":[{"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":
        {"activeAccountHeaderRenderer":{"accountName":{"runs":[{"text":"Alex"}]},
        "channelHandle":{"runs":[{"text":"@alex"}]},
        "accountPhoto":{"thumbnails":[
            {"url":"https://yt3.ggpht.com/a=s88","width":88,"height":88},
            {"url":"https://yt3.ggpht.com/a=s176","width":176,"height":176}]}}}}}}}]}"#;

    #[test]
    fn reads_the_account_photo_and_scans_all_actions() {
        assert_eq!(
            parse_account(MENU, None),
            Some(Account {
                name: "Alex".into(),
                handle: Some("@alex".into()),
                photo: Some("https://yt3.ggpht.com/a=s176-rj".into()),
            })
        );
        assert_eq!(
            parse_account(
                MENU,
                Some("https://yt3.ggpht.com/yti/b=s88-c-k-no-rj".into())
            ),
            Some(Account {
                name: "Alex".into(),
                handle: Some("@alex".into()),
                photo: Some("https://yt3.ggpht.com/yti/b=s88-c-k-no-rj".into()),
            }),
            "guide photo beats menu photo"
        );
        let second_action = r#"{"actions":[
            {"signalServiceEndpoint":{}},
            {"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":
              {"activeAccountHeaderRenderer":{"accountName":{"simpleText":"Sam"},
              "channelHandle":{"simpleText":""},
              "accountPhoto":{"thumbnails":[{"url":"https://yt3.ggpht.com/b=s176","width":176}]}}}}}}}]}"#;
        assert_eq!(
            parse_account(second_action, None),
            Some(Account {
                name: "Sam".into(),
                handle: None,
                photo: Some("https://yt3.ggpht.com/b=s176-rj".into()),
            })
        );
        let guide = r#"{"items":[],"userProfile":{"accountPhoto":{"thumbnails":[
            {"url":"https://yt3.ggpht.com/yti/b=s88-c-k-no-rj"}]}}}"#;
        assert_eq!(
            guide_photo(guide).as_deref(),
            Some("https://yt3.ggpht.com/yti/b=s88-c-k-no-rj")
        );
        assert_eq!(guide_photo(MENU), None);
        assert_eq!(parse_account("{}", None), None);
        assert_eq!(parse_account("not json", None), None);
    }

    #[test]
    fn lists_the_channels_to_act_as() {
        let item = |name: &str, page: Option<&str>, disabled: bool| {
            let page_token = page
                .map(|id| format!(r#",{{"pageIdToken":{{"pageId":"{id}"}}}}"#))
                .unwrap_or_default();
            format!(
                r#"{{"accountItem":{{"accountName":{{"simpleText":"{name}"}},"isDisabled":{disabled},
                "channelHandle":{{"runs":[{{"text":"@{name}"}}]}},
                "accountPhoto":{{"thumbnails":[{{"url":"https://yt3.ggpht.com/p=s88","width":88}}]}},
                "serviceEndpoint":{{"selectActiveIdentityEndpoint":{{"supportedTokens":[{{"accountStateToken":{{"hasChannel":true}}}}{page_token}]}}}}}}}}"#
            )
        };
        let items = [
            item("Me", None, false),
            item("Band", Some("111"), false),
            item("Gone", Some("222"), true),
            item("Odd", Some("3a"), false),
            item("", Some("444"), false),
        ]
        .join(",");
        let response = format!(
            r#"{{"actions":[{{"getMultiPageMenuAction":{{"menu":{{"multiPageMenuRenderer":{{"sections":[
            {{"accountSectionListRenderer":{{"contents":[{{"accountItemSectionRenderer":{{"contents":[{items}]}}}}]}}}}]}}}}}}}}]}}"#
        );
        let channels = parse_channels(&response);
        let names: Vec<&str> = channels.iter().map(|c| c.account.name.as_str()).collect();
        let pages: Vec<Option<&str>> = channels.iter().map(|c| c.page.as_deref()).collect();
        assert_eq!(names, ["Me", "Band"]);
        assert_eq!(pages, [None, Some("111")]);
        assert_eq!(channels[0].account.handle.as_deref(), Some("@Me"));
        assert_eq!(
            channels[0].account.photo.as_deref(),
            Some("https://yt3.ggpht.com/p=s88-rj")
        );
        assert!(parse_channels("not json").is_empty());
    }

    #[tokio::test]
    async fn api_account_wrappers_manage_sessions_and_channels() {
        let dir = std::env::temp_dir().join(format!("lily-api-acct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::secret::write(
            &dir.join("sign-in.bin"),
            r#"{"list":[{"id":1,"cookie":"SAPISID=one"},{"id":2,"cookie":"SAPISID=two","page":"111"}],"active":1}"#,
        )
        .unwrap();
        let api = Api::in_dir(&dir, None);
        assert_eq!(api.active_account_id(), Some(1));
        assert!(!api.is_brand_channel());
        assert_eq!(api.accounts().len(), 2);

        let alex = Account {
            name: "Alex".into(),
            handle: Some("@alex".into()),
            photo: None,
        };
        api.remember_account(alex.clone(), 1, None);
        assert_eq!(api.active_account(), Some(alex));

        assert!(api.choose_channel(1, Some("555".into())).await);
        assert!(api.is_brand_channel());
        assert_eq!(api.active_account(), None);
        assert!(!api.choose_channel(1, Some("bad".into())).await);
        assert!(!api.choose_channel(2, Some("777".into())).await);

        assert!(api.switch_account(2).await);
        assert_eq!(api.active_account_id(), Some(2));
        assert!(api.is_brand_channel());
        let (snap_id, snap_page, snap_acct, snap_api) = api.active_snapshot().unwrap();
        assert_eq!(snap_id, 2);
        assert_eq!(snap_page.as_deref(), Some("111"));
        assert_eq!(snap_acct, None);
        let snap_login = snap_api.pin.as_ref().and_then(|pin| pin.login()).unwrap();
        assert_eq!(snap_login.cookie, "SAPISID=two");
        assert_eq!(snap_login.page, snap_page);

        assert!(api.tube.note_renewal(&api.cookie().unwrap()));
        assert!(api.renewal_due(Duration::from_secs(3600)) > Duration::from_secs(3590));

        // removing an inactive account keeps active intact and refuses to drop the active one
        let rev_before = api.store_revision();
        assert!(!api.remove_inactive_account(2).await);
        assert!(api.remove_inactive_account(1).await);
        assert_eq!(api.store_revision(), rev_before);
        assert_eq!(api.active_account_id(), Some(2));

        // targeted sign-out ignores non-active ids and returns the new revision on removal
        assert_eq!(api.sign_out_id(1).await, None);
        let rev_out = api.sign_out_id(2).await.expect("signed out active");
        assert_eq!(rev_out, api.store_revision());
        assert!(rev_out > rev_before);
        assert!(!api.has_cookie());
        assert!(api.active_snapshot().is_none());
        assert!(api.account().await.unwrap().is_none());
        assert!(api.channels().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_validity_from_account_menu() {
        assert_eq!(signed_in_menu(MENU), Some(true));
        // Only an answer saying so signs out, not one missing the account or unreadable.
        assert_eq!(signed_in_menu(r#"{"actions":[]}"#), None);
        assert_eq!(signed_in_menu("<html>"), None);
        let signed_out = r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"0"}]}]},
            "actions":[{"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":
            {"activeAccountHeaderRenderer":{"accountName":{"runs":[{"text":"Alex"}]}}}}}}}]}"#;
        assert_eq!(signed_in_menu(signed_out), Some(false));

        assert_eq!(
            session_validity(|| async { Ok(MENU.to_owned()) }).await,
            Some(true)
        );
        assert_eq!(
            session_validity(|| async { Ok(r#"{"actions":[]}"#.to_owned()) }).await,
            None
        );
        assert_eq!(
            session_validity(|| async { Ok(signed_out.to_owned()) }).await,
            Some(false)
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Status(401, String::new())) }).await,
            Some(false)
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Status(403, String::new())) }).await,
            None
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Status(500, String::new())) }).await,
            None
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Failed("offline".into())) }).await,
            None
        );
    }

    #[test]
    fn a_renewal_counts_only_for_the_login_still_stored() {
        let sent = "SID=a; SAPISID=one";
        assert!(same_login(sent, Some("SID=b; SAPISID=one")), "rotated");
        assert!(
            !same_login(sent, Some("SID=a; SAPISID=two")),
            "signed in again"
        );
        assert!(!same_login(sent, None), "signed out");
        assert!(!same_login("SID=a", Some("SID=a")), "no login named");
    }
}
