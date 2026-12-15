use std::net::SocketAddr;
use std::path::PathBuf;

pub const DEFAULT_DAEMON_ADDR: &str = "127.0.0.1:17890";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub addr: SocketAddr,
    pub home: Option<PathBuf>,
    pub open_on_start: bool,
    pub autostart_daemon: bool,
}

impl AppConfig {
    pub fn from_env_and_args() -> Result<Self, String> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let env_addr = std::env::var("ANYMOUNT_ADDR").ok();
        let env_home = std::env::var("ANYMOUNT_HOME").ok();
        Self::parse(&args, env_addr.as_deref(), env_home.as_deref())
    }

    pub fn parse(
        args: &[String],
        env_addr: Option<&str>,
        env_home: Option<&str>,
    ) -> Result<Self, String> {
        let mut raw_addr: Option<String> = env_addr
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let mut home: Option<PathBuf> = env_home
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut open_on_start = true;
        let mut autostart_daemon = true;

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--addr" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing value after --addr".to_string())?;
                    raw_addr = Some(val.clone());
                }
                "--home" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing value after --home".to_string())?;
                    home = Some(PathBuf::from(val));
                }
                "--no-open" => open_on_start = false,
                "--no-autostart-daemon" => autostart_daemon = false,
                other => {
                    if let Some(v) = other.strip_prefix("--addr=") {
                        raw_addr = Some(v.to_string());
                    } else if let Some(v) = other.strip_prefix("--home=") {
                        home = Some(PathBuf::from(v));
                    } else {
                        return Err(format!("unknown option: {other}"));
                    }
                }
            }
            i += 1;
        }

        let addr_str = raw_addr.as_deref().unwrap_or(DEFAULT_DAEMON_ADDR);
        let addr: SocketAddr = addr_str
            .parse()
            .map_err(|e| format!("invalid daemon address '{addr_str}': {e}"))?;

        Ok(Self {
            addr,
            home,
            open_on_start,
            autostart_daemon,
        })
    }

    pub fn webui_url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    /// Named-mutex key scoped to the target daemon address so each daemon instance gets one app shell.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn mutex_name(&self) -> String {
        let mut key = String::from("Local\\AnyMountApp_");
        for ch in self.addr.to_string().chars() {
            if ch.is_ascii_alphanumeric() {
                key.push(ch);
            } else {
                key.push('_');
            }
        }
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_env_and_cli_overrides() {
        let def = AppConfig::parse(&[], None, None).unwrap();
        assert_eq!(def.addr.to_string(), DEFAULT_DAEMON_ADDR);
        assert_eq!(def.home, None);
        assert!(def.open_on_start);
        assert!(def.autostart_daemon);
        assert_eq!(def.mutex_name(), "Local\\AnyMountApp_127_0_0_1_17890");

        let args: Vec<String> = [
            "--addr",
            "127.0.0.1:19999",
            "--home=C:\\Temp\\am",
            "--no-open",
            "--no-autostart-daemon",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let cfg = AppConfig::parse(&args, Some("127.0.0.1:18888"), Some("C:\\ignored")).unwrap();
        assert_eq!(cfg.addr.to_string(), "127.0.0.1:19999");
        assert_eq!(cfg.home, Some(PathBuf::from("C:\\Temp\\am")));
        assert!(!cfg.open_on_start);
        assert!(!cfg.autostart_daemon);
    }
}
