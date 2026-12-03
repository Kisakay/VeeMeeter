//! Lien avec EasyPeasyEffects (effets micro) : un strip matériel peut lire le
//! micro nettoyé par EasyPeasyEffects au lieu du micro brut. Le daemon
//! VeeMeeter devient alors client du socket d'EasyPeasyEffects (une ligne
//! JSON par message, même principe que le nôtre) : il lui impose le micro du
//! strip, se déclare « gestionnaire » (affiché dans sa fenêtre) et relaie
//! preset et bypass. Aucune dépendance de code : seul le protocole compte.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Nom du nœud du micro virtuel d'EasyPeasyEffects.
pub const SOURCE: &str = "easypeasyeffects.mic";
const BIN: &str = "easypeasyeffects";
const UNIT: &str = "easypeasyeffects.service";

/// Ce que VeeMeeter retient de l'état d'EasyPeasyEffects.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Remote {
    pub input: Option<String>,
    pub target: Option<String>,
    pub preset: Option<String>,
    pub presets: Vec<String>,
    pub bypass: bool,
    pub running: bool,
    pub input_online: bool,
    pub managed_by: Option<String>,
    pub source: String,
}

impl Remote {
    /// Lit le message `state` d'EasyPeasyEffects ; les champs inconnus sont ignorés.
    pub fn parse(state: &Value) -> Remote {
        let cfg = &state["config"];
        let s = |v: &Value| v.as_str().map(str::to_string);
        Remote {
            input: s(&cfg["input"]),
            target: s(&cfg["target"]),
            preset: s(&cfg["preset"]),
            presets: state["presets"]
                .as_array()
                .map(|a| a.iter().filter_map(|p| s(&p["name"])).collect())
                .unwrap_or_default(),
            bypass: cfg["bypass"].as_bool().unwrap_or(false),
            running: state["running"].as_bool().unwrap_or(false),
            input_online: state["input_online"].as_bool().unwrap_or(false),
            managed_by: s(&state["managed_by"]),
            source: s(&state["source_name"]).unwrap_or_else(|| SOURCE.to_string()),
        }
    }
}

pub enum Event {
    State(Remote),
    Down,
}

/// Connexion au daemon EasyPeasyEffects, rétablie toute seule.
pub struct Link {
    stream: Arc<Mutex<Option<UnixStream>>>,
}

impl Link {
    /// Thread de connexion : (re)connexion chaque seconde, `notify` à chaque état.
    pub fn start(notify: impl Fn(Event) + Send + 'static) -> Link {
        let stream: Arc<Mutex<Option<UnixStream>>> = Arc::default();
        let shared = stream.clone();
        std::thread::Builder::new()
            .name("epe-link".into())
            .spawn(move || {
                loop {
                    if let Ok(s) = UnixStream::connect(socket_path())
                        && let Ok(reader) = s.try_clone()
                    {
                        let _ = s.set_write_timeout(Some(Duration::from_millis(200)));
                        *shared.lock().unwrap() = Some(s);
                        if write_line(&shared, &json!({"cmd": "subscribe", "meters": false})) {
                            for line in BufReader::new(reader).lines() {
                                let Ok(line) = line else { break };
                                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                                if v["msg"] == "state" {
                                    notify(Event::State(Remote::parse(&v["state"])));
                                }
                            }
                        }
                        *shared.lock().unwrap() = None;
                        notify(Event::Down);
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .expect("spawn epe thread");
        Link { stream }
    }

    /// Envoie une commande ; `false` si EasyPeasyEffects n'est pas joignable.
    pub fn send(&self, cmd: Value) -> bool {
        write_line(&self.stream, &cmd)
    }
}

fn write_line(stream: &Mutex<Option<UnixStream>>, cmd: &Value) -> bool {
    let mut guard = stream.lock().unwrap();
    let Some(s) = guard.as_mut() else { return false };
    if writeln!(s, "{cmd}").is_err() {
        // Le thread de lecture verra la fin de la connexion et préviendra.
        let _ = s.shutdown(std::net::Shutdown::Both);
        *guard = None;
        return false;
    }
    true
}

/// Socket d'EasyPeasyEffects (même règle que chez lui).
fn socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir).join("easypeasyeffects.sock"),
        None => PathBuf::from(format!("/tmp/easypeasyeffects-{}.sock", uid())),
    }
}

fn uid() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("Uid:")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()))
        .unwrap_or(0)
}

/// EasyPeasyEffects est installé (dans le `PATH`).
pub fn installed() -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(BIN).is_file()))
}

/// Démarre le daemon EasyPeasyEffects sans bloquer la boucle PipeWire : son
/// service systemd s'il existe (il vit alors hors du nôtre), sinon le binaire
/// détaché.
pub fn spawn_daemon() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let r = std::thread::Builder::new().name("epe-spawn".into()).spawn(|| {
        let systemd = Command::new("systemctl")
            .args(["--user", "start", UNIT])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(systemd, Ok(s) if s.success()) {
            return;
        }
        match Command::new(BIN)
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
        {
            Ok(mut child) => {
                let _ = child.wait();
            }
            Err(e) => log::warn!("cannot start EasyPeasyEffects: {e}"),
        }
    });
    if let Err(e) = r {
        log::warn!("cannot start EasyPeasyEffects: {e}");
    }
}

pub fn manage(by: Option<&str>) -> Value {
    json!({"cmd": "manage", "by": by})
}

pub fn set_input(device: &str) -> Value {
    json!({"cmd": "set_input", "device": device})
}

pub fn clear_target() -> Value {
    json!({"cmd": "set_target", "sink": null})
}

pub fn load_preset(name: &str) -> Value {
    json!({"cmd": "load_preset", "name": name})
}

pub fn bypass(on: Option<bool>) -> Value {
    json!({"cmd": "bypass", "on": on})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_easypeasyeffects_state() {
        let v: Value = serde_json::from_str(
            r#"{"config":{"name":"Mic","input":"alsa_input.usb","target":null,"bypass":true,
                "preset":"Broadcast","effect":[]},
                "presets":[{"name":"Clean voice","builtin":true},{"name":"Mine","builtin":false}],
                "running":true,"input_online":true,"source_name":"easypeasyeffects.mic",
                "managed_by":"VeeMeeter · Mic","future_field":1}"#,
        )
        .unwrap();
        let r = Remote::parse(&v);
        assert_eq!(r.input.as_deref(), Some("alsa_input.usb"));
        assert_eq!(r.target, None);
        assert!(r.bypass && r.running && r.input_online);
        assert_eq!(r.presets, ["Clean voice", "Mine"]);
        assert_eq!(r.managed_by.as_deref(), Some("VeeMeeter · Mic"));
        assert_eq!(Remote::parse(&json!({})).source, SOURCE);
    }

    #[test]
    fn commands_match_easypeasyeffects_protocol() {
        assert_eq!(manage(None), serde_json::from_str::<Value>(r#"{"cmd":"manage","by":null}"#).unwrap());
        assert_eq!(set_input("x")["cmd"], "set_input");
        assert_eq!(bypass(Some(true))["on"], true);
    }
}
