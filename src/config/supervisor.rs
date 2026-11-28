//! Configuration from the Home Assistant Supervisor's API.
//!
//! A Home Assistant app's options cannot reach this program as a file: the Supervisor writes
//! `/data/options.json` readable by root alone, and the release image runs unprivileged. What every app may do
//! instead is ask the Supervisor over HTTP — `GET /addons/self/options/config` for its own options and
//! `GET /services/mqtt` for the broker — with the token the Supervisor puts in `SUPERVISOR_TOKEN`.
//!
//! Each answer is deserialised in one step into a type of its own, [`Options`] and [`MqttService`], inside the
//! Supervisor's `{"result": "ok", "data": …}` envelope. The Supervisor checks options against the app's schema
//! before answering, so a value of the wrong type means the app and this image disagree. An option this
//! version does not know is collected and reported rather than refused, so an app that adds an option does not
//! stop an older image from starting.

use std::path::PathBuf;
use std::time::Duration;

use http_body_util::{BodyExt as _, Empty, Limited};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use snafu::{OptionExt as _, ResultExt as _, Snafu};

use super::Config;
use crate::driver::arbiter::Mode;

/// How long one request may take, connection included. The Supervisor answers from memory.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The largest answer read. Options and a broker description are a few hundred bytes.
const MAX_ANSWER: usize = 1024 * 1024;

/// Why configuration could not be taken from the Supervisor. Startup stops on any of these: a bridge that fell
/// back to its defaults would be a bridge configured by nobody.
#[derive(Debug, Snafu)]
pub enum SupervisorError {
    /// The runtime the requests run on could not be started.
    #[snafu(display("could not start the async runtime"))]
    Runtime {
        /// What starting it said.
        source: std::io::Error,
    },
    /// The setting holds something that is not a URL.
    #[snafu(display("{url:?} is not a URL"))]
    Url {
        /// The setting's value.
        url: String,
        /// What parsing it said.
        source: http::uri::InvalidUri,
    },
    /// The request could not be put together.
    #[snafu(display("GET {url}: the request could not be built"))]
    Request {
        /// Where it was going.
        url: String,
        /// What building it said.
        source: http::Error,
    },
    /// Nothing answered, or the connection failed.
    #[snafu(display("GET {url}"))]
    Transport {
        /// Where it was going.
        url: String,
        /// What the client said.
        source: hyper_util::client::legacy::Error,
    },
    /// The answer stopped short or was too long.
    #[snafu(display("GET {url}: the answer could not be read"))]
    Body {
        /// Where it came from.
        url: String,
        /// What reading it said.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// No answer in time.
    #[snafu(display("GET {url}: no answer within {} s", TIMEOUT.as_secs()))]
    TimedOut {
        /// Where it was going.
        url: String,
    },
    /// An error status, with the Supervisor's explanation when it gave one.
    #[snafu(display("GET {url}: answered {status}{}", message.as_ref().map(|message| format!(": {message}")).unwrap_or_default()))]
    Refused {
        /// Where it came from.
        url: String,
        /// The status.
        status: http::StatusCode,
        /// The envelope's `message`.
        message: Option<String>,
    },
    /// The answer is not the envelope, or what it carries is not the expected object.
    #[snafu(display("GET {url}: the answer does not fit"))]
    Malformed {
        /// Where it came from.
        url: String,
        /// What deserialising it said.
        source: serde_json::Error,
    },
    /// A success status whose envelope says `error`, or says `ok` and carries nothing.
    #[snafu(display("GET {url}: {message}"))]
    Unanswered {
        /// Where it came from.
        url: String,
        /// The envelope's `message`, or what was missing.
        message: String,
    },
    /// More schedule slots than the device has.
    #[snafu(display("option slots: {slots} is not between 1 and 9"))]
    Slots {
        /// The value given.
        slots: u16,
    },
    /// A broker without a host.
    #[snafu(display("the broker the Supervisor names has no host"))]
    NoHost,
}

/// What the Supervisor contributed, reported once logging is up.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Options this version does not know, which were ignored.
    pub unknown: Vec<String>,
    /// The broker the Supervisor named, as `host:port`, when it was asked for one.
    pub broker: Option<String>,
}

/// Every answer from the Supervisor's API: `{"result": "ok", "data": …}`, or `"error"` with a `message`.
#[derive(Debug, Deserialize)]
struct Answer<T> {
    /// `ok` or `error`.
    result: Outcome,
    /// What was asked for, when the result is `ok`.
    data: Option<T>,
    /// The Supervisor's explanation, when it is `error`.
    message: Option<String>,
}

/// Whether the Supervisor did what was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    /// It did.
    Ok,
    /// It did not.
    Error,
}

/// The app's options, as the form in Home Assistant sets them.
///
/// Each is the setting of the same name, and absent or `null` leaves that setting alone. `log_level` and
/// `mqtt_password` are `--log` and `--mqtt-pass`, spelled out because they read better in a form.
#[derive(Debug, Default, Deserialize)]
struct Options {
    allow_writes: Option<bool>,
    allow_power_plus: Option<bool>,
    cloud_relay: Option<bool>,
    relay_mode: Option<Mode>,
    cloud_resolver: Option<String>,
    allow_from: Option<String>,
    allow_devices: Option<String>,
    slots: Option<u16>,
    offline_after: Option<u64>,
    mqtt_url: Option<String>,
    mqtt_user: Option<String>,
    mqtt_password: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    log_level: Option<String>,
    /// Whatever else the answer holds; only the names are used.
    #[serde(flatten)]
    unknown: Map<String, Value>,
}

/// The broker, as `GET /services/mqtt` describes it.
#[derive(Debug, Deserialize)]
struct MqttService {
    host: String,
    port: u16,
    #[serde(default)]
    ssl: bool,
    username: Option<String>,
    password: Option<String>,
}

/// `config` with the options from `options_url` applied, then the broker from `service_url` unless the
/// options name one of their own.
///
/// The options win over the command line and the environment, and the Supervisor's broker over the options'
/// credentials; whatever neither sets keeps its value. Both requests carry `SUPERVISOR_TOKEN` when it is set.
///
/// # Errors
///
/// [`SupervisorError`], naming the request or the option at fault.
pub(super) fn configure(
    config: &Config,
    options_url: &str,
    service_url: Option<&str>,
) -> Result<(Config, Applied), SupervisorError> {
    let token = std::env::var("SUPERVISOR_TOKEN").ok().filter(|token| !token.is_empty());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context(RuntimeSnafu)?;

    let (options, service) = runtime.block_on(async {
        let options: Options = fetch(options_url, token.as_deref()).await?;
        let service: Option<MqttService> = match service_url {
            Some(url) if !options.names_broker() => Some(fetch(url, token.as_deref()).await?),
            _ => None,
        };
        Ok::<_, SupervisorError>((options, service))
    })?;

    let mut config = config.clone();
    let mut applied = options.apply(&mut config)?;
    if let Some(service) = service {
        applied.broker = Some(service.apply(&mut config)?);
    }
    Ok((config, applied))
}

/// Fetch one answer and deserialise what it carries.
async fn fetch<T: DeserializeOwned>(url: &str, token: Option<&str>) -> Result<T, SupervisorError> {
    let uri = url.parse::<http::Uri>().context(UrlSnafu { url })?;
    let mut request = http::Request::get(uri).header(http::header::ACCEPT, "application/json");
    if let Some(token) = token {
        request = request.header(http::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = request.body(Empty::<Bytes>::new()).context(RequestSnafu { url })?;

    // Plain HTTP: the Supervisor is reached inside Home Assistant's own network. The client refuses any
    // other scheme itself.
    let client: Client<_, Empty<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let exchange = async {
        let response = client.request(request).await.context(TransportSnafu { url })?;
        let status = response.status();
        let body = Limited::new(response.into_body(), MAX_ANSWER)
            .collect()
            .await
            .context(BodySnafu { url })?
            .to_bytes();
        Ok::<_, SupervisorError>((status, body))
    };
    let (status, body) = tokio::time::timeout(TIMEOUT, exchange)
        .await
        .ok()
        .context(TimedOutSnafu { url })??;

    read(url, status, &body)
}

/// What an answer carries. One shape for every status: an error answer carries the same envelope, with a
/// message and no data.
fn read<T: DeserializeOwned>(url: &str, status: http::StatusCode, body: &[u8]) -> Result<T, SupervisorError> {
    let answer = serde_json::from_slice::<Answer<T>>(body);
    if !status.is_success() {
        return RefusedSnafu {
            url,
            status,
            message: answer.ok().and_then(|answer| answer.message),
        }
        .fail();
    }

    let answer = answer.context(MalformedSnafu { url })?;
    match (answer.result, answer.data) {
        (Outcome::Ok, Some(data)) => Ok(data),
        (Outcome::Ok, None) => UnansweredSnafu {
            url,
            message: "the answer says ok but carries no data",
        }
        .fail(),
        (Outcome::Error, _) => UnansweredSnafu {
            url,
            message: answer.message.unwrap_or_else(|| "the answer is an error".to_owned()),
        }
        .fail(),
    }
}

impl Options {
    /// Whether the options name a broker of their own, which then wins over the Supervisor's.
    fn names_broker(&self) -> bool {
        self.mqtt_url.as_ref().is_some_and(|url| !url.is_empty())
    }

    /// Set each option given onto `config`, and say which were not understood.
    fn apply(self, config: &mut Config) -> Result<Applied, SupervisorError> {
        fn set<T>(setting: &mut T, option: Option<T>) {
            if let Some(value) = option {
                *setting = value;
            }
        }
        fn set_some<T>(setting: &mut Option<T>, option: Option<T>) {
            if option.is_some() {
                *setting = option;
            }
        }

        if let Some(slots) = self.slots
            && !(1..=9).contains(&slots)
        {
            return SlotsSnafu { slots }.fail();
        }

        set(&mut config.allow_writes, self.allow_writes);
        set(&mut config.allow_power_plus, self.allow_power_plus);
        set(&mut config.cloud_relay, self.cloud_relay);
        set(&mut config.relay_mode, self.relay_mode);
        set(&mut config.cloud_resolver, self.cloud_resolver);
        set(&mut config.allow_from, self.allow_from);
        set(&mut config.allow_devices, self.allow_devices);
        set(&mut config.slots, self.slots);
        set(&mut config.offline_after, self.offline_after);
        set_some(&mut config.mqtt_url, self.mqtt_url);
        set_some(&mut config.mqtt_user, self.mqtt_user);
        set_some(&mut config.mqtt_pass, self.mqtt_password);
        set_some(&mut config.tls_cert, self.tls_cert);
        set_some(&mut config.tls_key, self.tls_key);
        set(&mut config.log, self.log_level);

        Ok(Applied {
            unknown: self.unknown.into_iter().map(|(name, _)| name).collect(),
            broker: None,
        })
    }
}

impl MqttService {
    /// Point `config` at this broker, and return its address for the log.
    ///
    /// Credentials are always replaced, with none when the answer has none, so a user or a password file left
    /// in the environment is never paired with a broker it was not meant for.
    fn apply(self, config: &mut Config) -> Result<String, SupervisorError> {
        snafu::ensure!(!self.host.is_empty(), NoHostSnafu);
        let address = if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let scheme = if self.ssl { "mqtts" } else { "mqtt" };

        config.mqtt_url = Some(format!("{scheme}://{address}"));
        config.mqtt_user = self.username;
        config.mqtt_pass = self.password;
        config.mqtt_pass_file = None;
        Ok(address)
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use http::StatusCode;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::{MqttService, Options, SupervisorError, fetch, read};
    use crate::config::Config;
    use crate::driver::arbiter::Mode;

    fn config() -> Config {
        Config::try_parse_from(["heliobridge"]).expect("parse")
    }

    /// What a successful answer carries.
    fn ok<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, SupervisorError> {
        read("http://supervisor/test", StatusCode::OK, body)
    }

    /// An error and its causes, as the log shows it.
    fn describe(error: &dyn std::error::Error) -> String {
        let mut text = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            text = format!("{text}: {cause}");
            source = cause.source();
        }
        text
    }

    /// Serve one canned HTTP answer and hand back the request it received.
    async fn serve_once(status: &'static str, body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!(
            "http://{}/addons/self/options/config",
            listener.local_addr().expect("address")
        );
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut request = vec![0u8; 4096];
            let read = stream.read(&mut request).await.expect("read");
            let answer = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).await.expect("write");
            String::from_utf8_lossy(request.get(..read).unwrap_or_default()).into_owned()
        });
        (url, server)
    }

    #[tokio::test]
    async fn fetching_sends_the_token_and_unwraps_the_envelope() {
        let (url, server) = serve_once("200 OK", r#"{"result":"ok","data":{"allow_writes":false,"slots":2}}"#).await;
        let options: Options = fetch(&url, Some("secret")).await.expect("fetched");

        assert_eq!(options.slots, Some(2));
        assert_eq!(options.allow_writes, Some(false));
        let request = server.await.expect("served").to_ascii_lowercase();
        assert!(request.contains("authorization: bearer secret"), "{request}");
    }

    #[tokio::test]
    async fn a_refusal_names_the_url_and_carries_the_supervisors_message() {
        let (url, server) = serve_once("403 Forbidden", r#"{"result":"error","message":"no access"}"#).await;
        let error = describe(&fetch::<Options>(&url, None).await.expect_err("refused"));

        assert!(
            error.contains(&url) && error.contains("403") && error.contains("no access"),
            "{error}"
        );
        let request = server.await.expect("served").to_ascii_lowercase();
        assert!(!request.contains("authorization"), "no token, no header: {request}");
    }

    #[test]
    fn a_value_of_the_wrong_type_or_no_envelope_is_malformed() {
        let malformed = |body: &[u8]| matches!(ok::<Options>(body), Err(SupervisorError::Malformed { .. }));
        assert!(malformed(br#"{"result":"ok","data":{"slots":"two"}}"#));
        assert!(malformed(br#"{"result":"ok","data":{"relay_mode":"everything"}}"#));
        assert!(malformed(br#"{"slots":1}"#), "the envelope is required");
    }

    #[test]
    fn options_override_the_settings_and_unknown_ones_are_reported_not_fatal() {
        // The shape the Supervisor returns for the app's form: defaults filled in, unset optionals null.
        let options = ok::<Options>(
            br#"{"result":"ok","data":{
                "allow_writes": false, "cloud_relay": true, "relay_mode": "observer",
                "cloud_resolver": "86.54.11.100,9.9.9.10", "slots": 3, "log_level": "debug",
                "mqtt_password": "pw", "tls_cert": null, "added_later": [1, 2]
            }}"#,
        )
        .expect("options");
        let mut config = config();

        let applied = options.apply(&mut config).expect("applied");

        assert!(!config.allow_writes);
        assert!(config.cloud_relay);
        assert_eq!(config.relay_mode, Mode::Observer);
        assert_eq!(config.cloud_resolvers().expect("resolvers").len(), 2);
        assert_eq!(config.slots, 3);
        assert_eq!(config.log, "debug");
        assert_eq!(config.mqtt_pass.as_deref(), Some("pw"));
        assert!(config.tls_cert.is_none(), "null leaves the setting alone");
        assert!(config.allow_power_plus, "absent leaves the default");
        assert_eq!(applied.unknown, ["added_later"]);
    }

    #[test]
    fn slots_outside_what_the_device_has_are_refused() {
        let options = ok::<Options>(br#"{"result":"ok","data":{"slots":10}}"#).expect("options");
        let error = options.apply(&mut config()).expect_err("refused");
        assert!(matches!(error, SupervisorError::Slots { slots: 10 }), "{error}");
    }

    #[test]
    fn only_a_non_empty_mqtt_url_names_a_broker() {
        let names = |body: &[u8]| ok::<Options>(body).expect("options").names_broker();
        assert!(names(br#"{"result":"ok","data":{"mqtt_url":"mqtt://broker"}}"#));
        assert!(!names(br#"{"result":"ok","data":{"mqtt_url":""}}"#));
        assert!(!names(br#"{"result":"ok","data":{"mqtt_url":null}}"#));
        assert!(!names(br#"{"result":"ok","data":{}}"#));
    }

    #[test]
    fn the_supervisors_broker_replaces_the_broker_settings() {
        // The shape `GET /services/mqtt` returns for the Mosquitto app.
        let service = ok::<MqttService>(
            br#"{"result":"ok","data":{"host":"core-mosquitto","port":1883,"ssl":false,
                "protocol":"3.1.1","username":"addons","password":"generated"}}"#,
        )
        .expect("service");
        let mut config = config();
        config.mqtt_pass_file = Some("stray".into());

        let address = service.apply(&mut config).expect("applied");

        assert_eq!(address, "core-mosquitto:1883");
        assert_eq!(config.mqtt_url.as_deref(), Some("mqtt://core-mosquitto:1883"));
        assert_eq!(config.mqtt_user.as_deref(), Some("addons"));
        assert_eq!(config.mqtt_password().expect("password").as_deref(), Some("generated"));

        let tls =
            ok::<MqttService>(br#"{"result":"ok","data":{"host":"fd00::1","port":8883,"ssl":true}}"#).expect("service");
        let mut config = Config::try_parse_from(["heliobridge", "--mqtt-user", "stray"]).expect("parse");
        tls.apply(&mut config).expect("applied");
        assert_eq!(config.mqtt_url.as_deref(), Some("mqtts://[fd00::1]:8883"));
        assert!(config.mqtt_user.is_none(), "no credentials in the answer, none kept");

        assert!(ok::<MqttService>(br#"{"result":"ok","data":{"port":1883}}"#).is_err());
    }
}
