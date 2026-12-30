use anyhow::{anyhow, Context};
use libarp::interfaces::Interface;
use rtnetlink::Handle;

use crate::proxy::net::arp::gratuitous_arp;
use crate::proxy::net::bridge::{bash_c, execute, NetEnv};
use crate::proxy::net::ping::GatewayPing;

#[cfg(target_os = "linux")]
pub(crate) async fn set_net(
    handle: &mut Handle,
    net_env: &mut NetEnv,
    proxy_ports: Option<String>,
    listen_port: u16,
    safe: bool,
) -> anyhow::Result<GatewayPing> {
    net_env
        .setenv_bridge(handle, proxy_ports.as_deref(), listen_port, safe)
        .await?;
    let restore_dns = "cp /etc/resolv.conf.bak /etc/resolv.conf";
    let arp_interface = Interface::new_by_name(net_env.veth4.clone().as_str())
        .context("proxy veth not found for ARP")?;
    gratuitous_arp(
        arp_interface.clone(),
        arp_interface
            .get_ip()
            .context("proxy veth has no IPv4 address")?,
        arp_interface.get_mac(),
    )
    .unwrap_or_else(|e| tracing::error!("gratuitous arp send fail : {}", e));

    let _ = execute(bash_c(restore_dns));

    let gateway = default_net::get_default_gateway().map_err(|e| anyhow!(e))?;
    GatewayPing::start(gateway.ip_addr).await
}

#[cfg(target_os = "windows")]
pub fn set_env() {}
