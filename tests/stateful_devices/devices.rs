//! Fake Tasmota and Shelly Gen2 devices that keep what they are sent: relay
//! positions, the running firmware and the stored OTA URL.
//!
//! Command and RPC shapes follow the vendors' published references
//! (tasmota.github.io/docs/Commands, shelly-api-docs.shelly.cloud) and the
//! fixtures the other tests here use. None of this is verified against a
//! physical device. In particular:
//! - a Tasmota device with a web password refuses a wrong or missing one with
//!   HTTP 401 and a `WARNING` body;
//! - a firmware install takes effect at once, where a real device reboots;
//! - the version an OTA URL delivers is whatever the test says it delivers;
//! - Shelly authentication is not modelled, so no test sets a Shelly password.
//!
//! A request a fake does not implement fails the test that sent it. The one
//! exception is the other vendor's discovery probe, which gets a 404.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use switchkit::Vendor;

#[derive(Default)]
pub struct Record {
    pub relays: Vec<bool>,
    pub version: String,
    /// Tasmota's stored `OtaUrl` setting.
    pub ota_url: String,
    /// What each OTA URL installs.
    pub images: HashMap<String, String>,
    /// Shelly's newer stable release, when there is one.
    pub stable: Option<String>,
    pub password: Option<String>,
    /// A relay (0-based) that refuses to be switched.
    pub stuck: Option<usize>,
    unexpected: Vec<String>,
}

pub struct Fake {
    pub host: String,
    record: Arc<Mutex<Record>>,
}

pub const DEFAULT_OTA: &str = "http://ota.example.com/tasmota.bin";

impl Fake {
    pub async fn tasmota(relays: &[bool]) -> Fake {
        Fake::start(Vendor::Tasmota, relays, "14.2.0").await
    }

    pub async fn shelly(relays: &[bool]) -> Fake {
        Fake::start(Vendor::Shelly, relays, "1.4.4").await
    }

    async fn start(vendor: Vendor, relays: &[bool], version: &str) -> Fake {
        let record = Arc::new(Mutex::new(Record {
            relays: relays.to_vec(),
            version: version.into(),
            ota_url: DEFAULT_OTA.into(),
            ..Record::default()
        }));
        let app = match vendor {
            Vendor::Shelly => Router::new().fallback(shelly),
            _ => Router::new().fallback(tasmota),
        }
        .with_state(record.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Fake { host, record }
    }

    pub fn record(&self) -> MutexGuard<'_, Record> {
        self.record.lock().unwrap()
    }

    pub fn relays(&self) -> Vec<bool> {
        self.record().relays.clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert_eq!(
                self.record().unexpected,
                Vec::<String>::new(),
                "requests {} does not implement",
                self.host
            );
        }
    }
}

fn refuse(record: &mut Record, request: String) -> Response {
    record.unexpected.push(request);
    StatusCode::NOT_FOUND.into_response()
}

fn ok(body: Value) -> Response {
    axum::Json(body).into_response()
}

async fn tasmota(
    State(record): State<Arc<Mutex<Record>>>,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if uri.path() == "/shelly" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut record = record.lock().unwrap();
    let Some(cmnd) = query.get("cmnd").filter(|_| uri.path() == "/cm") else {
        return refuse(&mut record, uri.to_string());
    };
    if record.password.is_some() && query.get("password") != record.password.as_ref() {
        let warning = json!({"WARNING": "Need user=<username>&password=<password>"});
        return (StatusCode::UNAUTHORIZED, axum::Json(warning)).into_response();
    }
    let (command, argument) = cmnd.split_once(' ').unwrap_or((cmnd, ""));
    let text = |on: bool| if on { "ON" } else { "OFF" };
    let single = record.relays.len() == 1;
    let key = move |i: usize| match single {
        true => "POWER".to_string(),
        false => format!("POWER{}", i + 1),
    };
    match (command, argument) {
        ("Status", "0") => {
            let mut sts = json!({"Uptime": "1T02:03:04", "Wifi": {"RSSI": 76}});
            for (i, on) in record.relays.iter().enumerate() {
                sts[key(i)] = text(*on).into();
            }
            ok(json!({
                "Status": {"DeviceName": "Fake", "FriendlyName": ["Fake"], "Module": 1},
                "StatusFWR": {"Version": record.version},
                "StatusNET": {"IPAddress": "192.0.2.50", "Mac": "AA:BB:CC:00:11:22"},
                "StatusSTS": sts,
            }))
        }
        ("StateText", "") => ok(json!({"StateText1": "OFF", "StateText2": "ON"})),
        ("OtaUrl", "") => ok(json!({"OtaUrl": record.ota_url})),
        ("OtaUrl", url) => {
            record.ota_url = url.into();
            ok(json!({"OtaUrl": url}))
        }
        ("Upgrade", "1") => match record.images.get(&record.ota_url).cloned() {
            Some(version) => {
                record.version = version.clone();
                ok(json!({"Upgrade": format!("Version {version} from {}", record.ota_url)}))
            }
            None => {
                let request = format!("Upgrade from unknown URL {}", record.ota_url);
                refuse(&mut record, request)
            }
        },
        _ => {
            // `Power` without a number addresses the first relay.
            let relay = command.strip_prefix("Power").and_then(|n| match n {
                "" => Some(0),
                n => n.parse::<usize>().ok()?.checked_sub(1),
            });
            let Some(i) = relay.filter(|i| *i < record.relays.len()) else {
                return refuse(&mut record, cmnd.clone());
            };
            if record.stuck == Some(i) {
                return ok(json!({"Command": "Error"}));
            }
            record.relays[i] = match argument {
                "ON" => true,
                "OFF" => false,
                "TOGGLE" => !record.relays[i],
                _ => return refuse(&mut record, cmnd.clone()),
            };
            ok(json!({ key(i): text(record.relays[i]) }))
        }
    }
}

async fn shelly(State(record): State<Arc<Mutex<Record>>>, uri: Uri, body: Bytes) -> Response {
    if uri.path() == "/cm" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut record = record.lock().unwrap();
    let params: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let relay = params["id"]
        .as_u64()
        .map(|id| id as usize)
        .filter(|id| *id < record.relays.len());
    if uri.path().starts_with("/rpc/Switch.") && relay.is_some() && record.stuck == relay {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    match (uri.path(), relay) {
        ("/shelly", _) => ok(json!({
            "id": "shellyplus2pm-aabbccddeeff",
            "mac": "AABBCCDDEEFF",
            "model": "SNSW-102P16EU",
            "gen": 2,
            "ver": record.version,
            "app": "Plus2PM",
        })),
        ("/rpc/Shelly.GetStatus", _) => {
            let mut status = json!({"sys": {"uptime": 100}});
            for (id, on) in record.relays.iter().enumerate() {
                status[format!("switch:{id}")] = json!({"id": id, "output": on});
            }
            ok(status)
        }
        ("/rpc/Switch.GetStatus", Some(id)) => ok(json!({"id": id, "output": record.relays[id]})),
        ("/rpc/Switch.Set", Some(id)) if params["on"].is_boolean() => {
            let was_on = record.relays[id];
            record.relays[id] = params["on"] == true;
            ok(json!({ "was_on": was_on }))
        }
        ("/rpc/Switch.Toggle", Some(id)) => {
            let was_on = record.relays[id];
            record.relays[id] = !was_on;
            ok(json!({ "was_on": was_on }))
        }
        ("/rpc/Shelly.CheckForUpdate", _) => ok(match &record.stable {
            Some(version) => json!({"stable": {"version": version}}),
            None => json!({}),
        }),
        ("/rpc/Shelly.Update", _) if params["stage"] == "stable" && record.stable.is_some() => {
            record.version = record.stable.take().unwrap();
            ok(Value::Null)
        }
        ("/rpc/Shelly.Update", _)
            if params["stage"].is_null()
                && params["url"]
                    .as_str()
                    .is_some_and(|url| record.images.contains_key(url)) =>
        {
            record.version = record.images[params["url"].as_str().unwrap()].clone();
            ok(Value::Null)
        }
        _ => {
            let request = format!("{uri} {params}");
            refuse(&mut record, request)
        }
    }
}
