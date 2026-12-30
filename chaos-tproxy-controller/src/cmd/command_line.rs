use std::convert::TryInto;
use std::path::PathBuf;

use anyhow::{anyhow, Result};
use clap::{ArgAction, Parser};
use tokio::fs::read_to_string;
use tracing_subscriber::filter::LevelFilter;

use crate::proxy::config::Config;
use crate::raw_config::RawConfig;

#[derive(Debug, Parser)]
#[command(name = "chaos-tproxy", version, about = "The option of chaos-tproxy")]
pub struct Opt {
    /// path of config file, required if interactive and daemon mode is disabled
    #[arg(value_name = "FILE")]
    pub input: Option<PathBuf>,

    /// Allows applying json config by stdin/stdout
    #[arg(short, long)]
    pub interactive: bool,

    /// Verbose mode (-v, -vv, -vvv, etc.)
    #[arg(short, long, action = ArgAction::Count)]
    pub verbose: u8,

    /// Only run the sub proxy.
    #[arg(long)]
    pub proxy: bool,

    /// ipc path for sub proxy.
    #[arg(long)]
    pub ipc_path: Option<PathBuf>,
}

impl Opt {
    pub fn get_level_filter(&self) -> LevelFilter {
        match self.verbose {
            0 => LevelFilter::ERROR,
            1 => LevelFilter::INFO,
            2 => LevelFilter::DEBUG,
            _ => LevelFilter::TRACE,
        }
    }

    pub fn from_args_checked() -> Result<Self> {
        let opt = Self::try_parse()?;
        opt.validate()?;
        Ok(opt)
    }

    fn validate(&self) -> Result<()> {
        if self.proxy && self.ipc_path.is_none() {
            return Err(anyhow!("--proxy requires --ipc-path"));
        }
        if !self.interactive && !self.proxy && self.input.is_none() {
            return Err(anyhow!("config file is required when interactive mode and daemon mode is all disabled, use `-h | --help` for more details"));
        }
        Ok(())
    }
}

pub async fn get_config_from_opt(opt: &Opt) -> Result<Config> {
    match opt.input {
        None => RawConfig::default(),
        Some(ref path_buf) => {
            let buffer = read_to_string(path_buf).await?;
            match path_buf.extension().and_then(|ext| ext.to_str()) {
                Some("json") => serde_json::from_str(&buffer)?,
                Some("yaml") => yaml_serde::from_str(&buffer)?,
                _ => return Err(anyhow!("invalid file extension")),
            }
        }
    }
    .try_into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbosity_saturates_at_trace() {
        for (flag, level) in [
            ("-i", LevelFilter::ERROR),
            ("-iv", LevelFilter::INFO),
            ("-ivv", LevelFilter::DEBUG),
            ("-ivvv", LevelFilter::TRACE),
            ("-ivvvv", LevelFilter::TRACE),
        ] {
            let opt = Opt::try_parse_from(["tproxy", flag]).unwrap();
            assert_eq!(opt.get_level_filter(), level);
        }
    }

    #[test]
    fn validates_modes_and_proxy_socket() {
        for args in [
            &["tproxy"][..],
            &["tproxy", "--proxy"],
            &["tproxy", "--proxy", "-i"],
        ] {
            assert!(Opt::try_parse_from(args).unwrap().validate().is_err());
        }
        for args in [
            &["tproxy", "--proxy", "--ipc-path", "proxy.sock"][..],
            &["tproxy", "-i"],
            &["tproxy", "config.json"],
        ] {
            Opt::try_parse_from(args).unwrap().validate().unwrap();
        }
    }

    async fn load_file(extension: &str, content: &str) -> Result<Config> {
        let path = std::env::temp_dir()
            .join(uuid::Uuid::new_v4().to_string())
            .with_extension(extension);
        std::fs::write(&path, content)?;
        let mut opt = Opt::try_parse_from(["tproxy"])?;
        opt.input = Some(path.clone());
        let result = get_config_from_opt(&opt).await;
        std::fs::remove_file(path)?;
        result
    }

    #[tokio::test]
    async fn loads_default_json_and_yaml_configs() {
        let opt = Opt::try_parse_from(["tproxy", "-i"]).unwrap();
        let default: Config = RawConfig::default().try_into().unwrap();
        assert_eq!(get_config_from_opt(&opt).await.unwrap(), default);

        let json = load_file("json", r#"{"safe_mode":true}"#).await.unwrap();
        assert!(json.proxy_config.safe_mode);
        let yaml = load_file(
            "yaml",
            "proxy_ports: [80, 8080]
rules:
  - target: Request
    selector: {path: /example}
    actions: {abort: true}",
        )
        .await
        .unwrap()
        .proxy_config;
        assert_eq!(yaml.proxy_ports.as_deref(), Some("80,8080"));
        assert_eq!(yaml.rules[0].actions.abort, Some(true));
    }

    #[tokio::test]
    async fn rejects_unknown_extensions_invalid_syntax_and_missing_files() {
        for ext in ["yml", "txt"] {
            assert_eq!(
                load_file(ext, "{}").await.unwrap_err().to_string(),
                "invalid file extension"
            );
        }
        assert!(load_file("json", "{")
            .await
            .unwrap_err()
            .is::<serde_json::Error>());
        assert!(load_file("yaml", "proxy_ports: [")
            .await
            .unwrap_err()
            .is::<yaml_serde::Error>());

        let mut opt = Opt::try_parse_from(["tproxy"]).unwrap();
        opt.input = Some(std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4())));
        let error = get_config_from_opt(&opt).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
    }
}
