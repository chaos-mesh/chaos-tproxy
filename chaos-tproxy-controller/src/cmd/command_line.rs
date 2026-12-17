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
        if !opt.interactive && !opt.proxy && opt.input.is_none() {
            return Err(anyhow!("config file is required when interactive mode and daemon mode is all disabled, use `-h | --help` for more details"));
        }
        Ok(opt)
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
