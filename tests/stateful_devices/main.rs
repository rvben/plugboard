//! Drives the real router and poller against devices that keep their state,
//! and asserts what the devices and the config file hold after each action.

mod devices;

use std::path::PathBuf;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

use devices::{DEFAULT_OTA, Fake};
use plugboard::config::{Config, DeviceConfig};
use plugboard::fleet::device_id;
use plugboard::state::AppState;
use plugboard::{poller, routes, updates};
use switchkit::Vendor;

/// The running app with its config file, as one browser session sees it.
struct App {
    router: Router,
    state: AppState,
    path: PathBuf,
    cookie: String,
    token: String,
}

impl App {
    /// Saves `config` to a file of its own and starts from that file.
    async fn start(name: &str, config: Config) -> App {
        let path = std::env::temp_dir()
            .join(format!("plugboard-twin-{}-{name}", std::process::id()))
            .join("config.toml");
        config.save(&path).unwrap();
        App::boot(path).await
    }

    /// Starts from the config file alone, as after a process restart.
    async fn boot(path: PathBuf) -> App {
        let state = AppState::new(Config::load(&path).unwrap(), path.clone());
        let router = routes::router(state.clone(), false);
        poller::refresh_once(&state).await;
        let response = router
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let page = response.into_body().collect().await.unwrap().to_bytes();
        let page = String::from_utf8(page.to_vec()).unwrap();
        let token = between(&page, r#"name="csrf-token" content=""#, "\"").to_string();
        App {
            router,
            state,
            path,
            cookie,
            token,
        }
    }

    async fn post(&self, uri: &str, fields: &[(&str, &str)]) -> String {
        let (status, body) = self.send(uri, fields).await;
        assert_eq!(status, StatusCode::OK, "POST {uri}: {body}");
        body
    }

    async fn send(&self, uri: &str, fields: &[(&str, &str)]) -> (StatusCode, String) {
        let body = fields
            .iter()
            .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let request = Request::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, &self.cookie)
            .header("x-csrf-token", &self.token)
            .header("sec-fetch-site", "same-origin")
            .body(Body::from(body))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn get(&self, uri: &str) -> String {
        let request = Request::get(uri)
            .header(header::COOKIE, &self.cookie)
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&body).into_owned()
    }

    /// Posts a form, then submits the confirmation dialog it answers with,
    /// sending only the fields that dialog carries.
    async fn post_and_confirm(&self, uri: &str, fields: &[(&str, &str)]) -> String {
        let answer = self.post(uri, fields).await;
        let modal = between(&answer, r#"class="modal-backdrop""#, "</form>");
        let action = between(modal, r#"hx-post=""#, "\"");
        let hidden: Vec<(&str, String)> = modal
            .split(r#"<input type="hidden" name=""#)
            .skip(1)
            .map(|input| {
                (
                    input.split('"').next().unwrap(),
                    unescape(between(input, r#"value=""#, "\"")),
                )
            })
            .collect();
        let hidden: Vec<(&str, &str)> = hidden.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.post(action, &hidden).await
    }

    fn stored(&self) -> Config {
        Config::load(&self.path).unwrap()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
    }
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let after = text
        .split_once(start)
        .unwrap_or_else(|| panic!("no {start:?} in {text}"))
        .1;
    after.split_once(end).unwrap().0
}

/// Reads an attribute value the way a browser does.
fn unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

fn encode(value: &str) -> String {
    value.bytes().map(|b| format!("%{b:02X}")).collect()
}

fn device(name: &str, fake: &Fake, vendor: Vendor) -> DeviceConfig {
    DeviceConfig {
        name: name.into(),
        host: fake.host.clone(),
        password: None,
        protected: false,
        group: None,
        vendor,
        custom_ota: None,
    }
}

fn config(devices: Vec<DeviceConfig>) -> Config {
    Config {
        devices,
        ..Config::default()
    }
}

fn toggle_uri(fake: &Fake) -> String {
    format!("/device/{}/toggle", device_id(&fake.host))
}

#[tokio::test]
async fn toggle_switches_only_the_asked_channel() {
    let tasmota = Fake::tasmota(&[true, false]).await;
    let shelly = Fake::shelly(&[true, false]).await;
    let mut guarded = device("Guarded", &tasmota, Vendor::Tasmota);
    guarded.protected = true;
    let app = App::start(
        "toggle",
        config(vec![guarded, device("Open", &shelly, Vendor::Shelly)]),
    )
    .await;

    app.post(&toggle_uri(&tasmota), &[("relay", "2")]).await;
    assert_eq!(tasmota.relays(), [true, false], "switched without consent");
    app.post_and_confirm(&toggle_uri(&tasmota), &[("relay", "2")])
        .await;
    assert_eq!(tasmota.relays(), [true, true]);

    app.post(&toggle_uri(&shelly), &[("relay", "1")]).await;
    assert_eq!(shelly.relays(), [true, true]);
    app.post(&toggle_uri(&shelly), &[]).await;
    assert_eq!(shelly.relays(), [false, true]);
}

#[tokio::test]
async fn group_power_leaves_other_devices_alone() {
    let lamp = Fake::tasmota(&[true]).await;
    let fan = Fake::shelly(&[true]).await;
    let server = Fake::tasmota(&[true]).await;
    let mut in_group = device("Lamp", &lamp, Vendor::Tasmota);
    in_group.group = Some("Office".into());
    let mut guarded = device("Fan", &fan, Vendor::Shelly);
    guarded.group = Some("Office".into());
    guarded.protected = true;
    let app = App::start(
        "group",
        config(vec![
            in_group,
            guarded,
            device("Server", &server, Vendor::Tasmota),
        ]),
    )
    .await;

    app.post_and_confirm("/devices/power", &[("action", "off"), ("group", "Office")])
        .await;
    assert_eq!(
        [lamp.relays(), fan.relays(), server.relays()],
        [[false], [false], [true]]
    );
}

#[tokio::test]
async fn device_settings_are_stored_and_work_after_a_restart() {
    let first = Fake::tasmota(&[false]).await;
    let second = Fake::tasmota(&[false]).await;
    let found = Fake::shelly(&[false]).await;
    first.record().password = Some("first secret".into());
    second.record().password = Some("s&cond=#2".into());
    let mut kept = device("First", &first, Vendor::Tasmota);
    kept.password = Some("first secret".into());
    kept.protected = true;
    let app = App::start(
        "settings",
        config(vec![kept, device("Second", &second, Vendor::Tasmota)]),
    )
    .await;
    let host = second.host.as_str();

    app.post(
        "/settings/device/credentials",
        &[("host", host), ("password", "s&cond=#2")],
    )
    .await;
    app.post(
        "/settings/device/rename",
        &[("host", host), ("name", "Desk")],
    )
    .await;
    app.post(
        "/settings/device/group",
        &[("host", host), ("group", "Office")],
    )
    .await;
    app.post("/settings/poll-interval", &[("secs", "30")]).await;
    app.post(
        "/discover/add",
        &[("host", found.host.as_str()), ("name", "Porch")],
    )
    .await;

    let stored = app.stored();
    assert_eq!(stored.poll_interval_secs, 30);
    let rows: Vec<_> = stored
        .devices
        .iter()
        .map(|d| {
            (
                d.name.as_str(),
                d.password.as_deref(),
                d.protected,
                d.group.as_deref(),
                d.vendor,
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("First", Some("first secret"), true, None, Vendor::Tasmota),
            (
                "Desk",
                Some("s&cond=#2"),
                false,
                Some("Office"),
                Vendor::Tasmota
            ),
            ("Porch", None, false, None, Vendor::Shelly),
        ]
    );

    let restarted = App::boot(app.path.clone()).await;
    restarted.post(&toggle_uri(&second), &[]).await;
    restarted.post_and_confirm(&toggle_uri(&first), &[]).await;
    restarted.post(&toggle_uri(&found), &[]).await;
    assert_eq!(
        [first.relays(), second.relays(), found.relays()],
        [[true], [true], [true]]
    );
}

#[tokio::test]
async fn update_switches_keep_the_rest_of_the_update_settings() {
    let mut initial = Config::default();
    initial.updates.interval_secs = 3600;
    initial.updates.auto_apply = true;
    initial.updates.tasmota_release_url = "http://mirror.example.com/latest".into();
    let app = App::start("update-settings", initial).await;

    app.post("/settings/updates", &[("enabled", "true")]).await;
    let stored = app.stored().updates;
    assert_eq!(
        (
            stored.enabled,
            stored.auto_apply,
            stored.interval_secs,
            stored.tasmota_release_url.as_str(),
        ),
        (true, false, 3600, "http://mirror.example.com/latest")
    );
}

#[tokio::test]
async fn firmware_flash_installs_the_image_that_was_asked_for() {
    const CUSTOM: &str = "http://images.example.com/custom.bin?board=a&v=2";
    let tasmota = Fake::tasmota(&[true]).await;
    {
        let mut record = tasmota.record();
        record.images.insert(DEFAULT_OTA.into(), "15.5.0".into());
        record.images.insert(CUSTOM.into(), "14.6.0".into());
    }
    let shelly = Fake::shelly(&[true]).await;
    shelly.record().stable = Some("1.5.1".into());
    let app = App::start(
        "firmware",
        config(vec![
            device("Plug", &tasmota, Vendor::Tasmota),
            device("Relay", &shelly, Vendor::Shelly),
        ]),
    )
    .await;

    let uri = format!("/device/{}/firmware/update", device_id(&tasmota.host));
    app.post_and_confirm(&uri, &[("url", CUSTOM)]).await;
    assert_eq!(tasmota.record().ota_url, CUSTOM);
    assert_eq!(tasmota.record().version, "14.6.0");

    let uri = format!("/device/{}/firmware/update", device_id(&shelly.host));
    app.post_and_confirm(&uri, &[("url", "")]).await;
    assert_eq!(shelly.record().version, "1.5.1");

    // The poller reads the new versions back, which ends both updates.
    poller::refresh_once(&app.state).await;
    let phases = updates::snapshot(&app.state.inner.updates);
    for (fake, version) in [(&tasmota, "14.6.0"), (&shelly, "1.5.1")] {
        assert_eq!(
            phases[&device_id(&fake.host)].phase,
            updates::Phase::Applied {
                version: version.into()
            }
        );
    }
}

#[tokio::test]
async fn bulk_power_switches_every_relay_of_every_device() {
    let tasmota = Fake::tasmota(&[false, false]).await;
    let shelly = Fake::shelly(&[false, false]).await;
    let mut guarded = device("Strip", &tasmota, Vendor::Tasmota);
    guarded.protected = true;
    let mut grouped = device("Board", &shelly, Vendor::Shelly);
    grouped.group = Some("Office".into());
    let app = App::start("bulk-relays", config(vec![guarded, grouped])).await;

    let toast = app
        .post_and_confirm("/devices/power", &[("action", "on")])
        .await;
    assert_eq!(
        [tasmota.relays(), shelly.relays()],
        [[true, true], [true, true]]
    );
    assert!(toast.contains("<span>2 switched</span>"), "{toast}");

    app.post_and_confirm("/devices/power", &[("action", "off"), ("group", "Office")])
        .await;
    assert_eq!(
        [tasmota.relays(), shelly.relays()],
        [[true, true], [false, false]]
    );
}

#[tokio::test]
async fn bulk_power_reports_devices_where_only_some_relays_switched() {
    let tasmota = Fake::tasmota(&[true, true]).await;
    let shelly = Fake::shelly(&[true, true]).await;
    let dead = Fake::shelly(&[true]).await;
    tasmota.record().stuck = Some(0);
    shelly.record().stuck = Some(1);
    dead.record().stuck = Some(0);
    let app = App::start(
        "bulk-partial",
        config(vec![
            device("Strip", &tasmota, Vendor::Tasmota),
            device("Board", &shelly, Vendor::Shelly),
            device("Dead", &dead, Vendor::Shelly),
        ]),
    )
    .await;

    let toast = app
        .post_and_confirm("/devices/power", &[("action", "off")])
        .await;

    assert_eq!(
        [tasmota.relays(), shelly.relays(), dead.relays()],
        [vec![true, false], vec![false, true], vec![true]]
    );
    assert!(
        toast.contains(
            "<span>0 switched, 2 partly switched (Board 1 of 2 relays, Strip 1 of 2 relays), \
             1 failed</span>"
        ),
        "{toast}"
    );
}

#[tokio::test]
async fn a_shelly_is_not_offered_and_does_not_accept_a_firmware_url() {
    const CUSTOM: &str = "http://images.example.com/custom.zip";
    let shelly = Fake::shelly(&[true]).await;
    shelly.record().stable = Some("1.5.1".into());
    let tasmota = Fake::tasmota(&[true]).await;
    let app = App::start(
        "shelly-url",
        config(vec![
            device("Relay", &shelly, Vendor::Shelly),
            device("Plug", &tasmota, Vendor::Tasmota),
        ]),
    )
    .await;

    let page = app
        .get(&format!("/device/{}", device_id(&shelly.host)))
        .await;
    assert!(page.contains("Flash firmware"), "{page}");
    assert!(!page.contains("OTA URL"), "{page}");
    let page = app
        .get(&format!("/device/{}", device_id(&tasmota.host)))
        .await;
    assert!(page.contains("Flash a specific OTA URL"), "{page}");

    let uri = format!("/device/{}/firmware/update", device_id(&shelly.host));
    for fields in [
        vec![("url", CUSTOM)],
        vec![("url", CUSTOM), ("confirmed", "true")],
    ] {
        let (status, body) = app.send(&uri, &fields).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(shelly.record().version, "1.4.4");
}

const CUSTOM_IMAGE: &str = "http://images.example.com/custom.bin";
const OTHER_IMAGE: &str = "http://images.example.com/other.bin";
const OWNER_IMAGE: &str = "http://owner.example.com/tasmota.bin";

/// A Tasmota plug with one image behind each URL.
async fn tasmota_with_images() -> Fake {
    let tasmota = Fake::tasmota(&[true]).await;
    {
        let mut record = tasmota.record();
        for (url, version) in [
            (DEFAULT_OTA, "15.5.0"),
            (OWNER_IMAGE, "15.4.0"),
            (CUSTOM_IMAGE, "14.6.0"),
            (OTHER_IMAGE, "14.7.0"),
        ] {
            record.images.insert(url.into(), version.into());
        }
    }
    tasmota
}

/// Flashes `url` (empty for the device default) and lets the poller see it.
async fn flash(app: &App, fake: &Fake, url: &str) -> (String, String) {
    let uri = format!("/device/{}/firmware/update", device_id(&fake.host));
    app.post_and_confirm(&uri, &[("url", url)]).await;
    poller::refresh_once(&app.state).await;
    let record = fake.record();
    (record.version.clone(), record.ota_url.clone())
}

fn installed(version: &str, ota_url: &str) -> (String, String) {
    (version.into(), ota_url.into())
}

#[tokio::test]
async fn a_default_update_after_a_custom_flash_returns_to_the_devices_own_url() {
    let tasmota = tasmota_with_images().await;
    tasmota.record().ota_url = OWNER_IMAGE.into();
    let app = App::start(
        "restore-ota",
        config(vec![device("Plug", &tasmota, Vendor::Tasmota)]),
    )
    .await;

    assert_eq!(
        flash(&app, &tasmota, CUSTOM_IMAGE).await,
        installed("14.6.0", CUSTOM_IMAGE)
    );
    assert_eq!(
        flash(&app, &tasmota, OTHER_IMAGE).await,
        installed("14.7.0", OTHER_IMAGE)
    );
    let restarted = App::boot(app.path.clone()).await;
    assert_eq!(
        flash(&restarted, &tasmota, "").await,
        installed("15.4.0", OWNER_IMAGE)
    );
}

#[tokio::test]
async fn a_url_set_on_the_device_after_a_custom_flash_is_left_alone() {
    let tasmota = tasmota_with_images().await;
    let app = App::start(
        "owner-ota",
        config(vec![device("Plug", &tasmota, Vendor::Tasmota)]),
    )
    .await;

    flash(&app, &tasmota, CUSTOM_IMAGE).await;
    tasmota.record().ota_url = OWNER_IMAGE.into();

    assert_eq!(
        flash(&app, &tasmota, "").await,
        installed("15.4.0", OWNER_IMAGE)
    );
}

#[tokio::test]
async fn unattended_updates_leave_a_custom_image_until_someone_asks() {
    let feed = httpmock::MockServer::start_async().await;
    feed.mock_async(|when, then| {
        when.method(httpmock::Method::GET).path("/latest");
        then.status(200)
            .json_body(serde_json::json!({"tag_name": "v15.5.0"}));
    })
    .await;
    let tasmota = tasmota_with_images().await;
    let mut settings = config(vec![device("Plug", &tasmota, Vendor::Tasmota)]);
    settings.updates.auto_apply = true;
    settings.updates.tasmota_release_url = feed.url("/latest");
    let app = App::start("auto-ota", settings).await;
    flash(&app, &tasmota, CUSTOM_IMAGE).await;

    updates::check_fleet(&app.state).await;
    assert_eq!(tasmota.record().version, "14.6.0");
    assert_eq!(tasmota.record().ota_url, CUSTOM_IMAGE);

    app.post_and_confirm("/updates/apply-all", &[]).await;
    assert_eq!(tasmota.record().version, "15.5.0");
    assert_eq!(tasmota.record().ota_url, DEFAULT_OTA);
}

#[tokio::test]
async fn a_custom_flash_is_refused_when_the_url_to_put_back_cannot_be_saved() {
    let tasmota = tasmota_with_images().await;
    let app = App::start(
        "unsaved-ota",
        config(vec![device("Plug", &tasmota, Vendor::Tasmota)]),
    )
    .await;
    // A directory where the config file was makes every save fail.
    std::fs::remove_file(&app.path).unwrap();
    std::fs::create_dir(&app.path).unwrap();

    let uri = format!("/device/{}/firmware/update", device_id(&tasmota.host));
    let (status, body) = app
        .send(&uri, &[("url", CUSTOM_IMAGE), ("confirmed", "true")])
        .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(tasmota.record().ota_url, DEFAULT_OTA);
    std::fs::remove_dir(&app.path).unwrap();
}
