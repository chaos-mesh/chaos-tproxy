use std::convert::TryInto;
use std::net::{IpAddr, Ipv4Addr};
use std::process::Command;

use anyhow::{anyhow, ensure, Context, Result};
use default_net::{self, Gateway};
use futures::TryStreamExt;
use iproute2_rs::ip::iproute::del_routes;
use libarp::interfaces::Interface;
use pnet::datalink::NetworkInterface;
use pnet::ipnetwork::{IpNetwork, Ipv4Network};
use rtnetlink::packet::address::Nla as AddressNla;
use rtnetlink::packet::route::Nla;
use rtnetlink::packet::{AddressMessage, RouteMessage};
use rtnetlink::Handle;
use uuid::Uuid;

use crate::proxy::net::arp::gratuitous_arp;
use crate::proxy::net::firewall::{install_inner, OuterNat};
use crate::proxy::net::routes::{
    generated_address_route, get_routes_noblock, remove_generated_address_route, restore_routes,
    retain_displaced_routes, route_uses_device,
};

#[derive(Debug)]
pub struct NetEnv {
    pub netns: String,
    pub device: String,
    pub ip: String,

    bridge1: String,
    bridge2: String,

    veth1: String,
    veth2: String,
    veth3: String,
    pub veth4: String,

    device_index: u32,
    restore: RestoreState,
}

#[derive(Debug, Default)]
struct RestoreState {
    baseline_routes: Vec<RouteMessage>,
    displaced_routes: Vec<RouteMessage>,
    restored_routes: Vec<RouteMessage>,
    generated_address_route: Option<RouteMessage>,
    outer_nat: Option<OuterNat>,
    arp_filter: Option<String>,
    gateway: Option<(String, String)>,
    dns_saved: bool,
    address_removed: bool,
    broadcast: Option<String>,
    address_to_announce: Option<Ipv4Addr>,
    namespace_created: bool,
    bridge_created: bool,
    veth1_created: bool,
    veth4_created: bool,
}

impl NetEnv {
    pub fn new() -> Result<Self> {
        let interfaces = pnet::datalink::interfaces();
        let prefix = loop {
            let key = Uuid::new_v4().to_string()[0..13].to_string();
            // For avoid there are any interface named start with key.
            if interfaces
                .iter()
                .all(|i| !i.name.as_str().starts_with(&key))
            {
                break key;
            }
        };
        let device = get_default_interface()?;
        let netns = prefix.clone() + "ns";
        let bridge1 = prefix.clone() + "b1";
        let veth1 = prefix.clone() + "v1";
        let veth2 = "veth0".to_string();
        let bridge2 = prefix.clone() + "b2";
        let veth3 = "veth1".to_string();
        let veth4 = prefix + "v4";
        let ip = get_ipv4(&device).context("default interface has no IPv4 address")?;

        Ok(Self {
            netns,
            device_index: device.index,
            device: device.name,
            ip,
            bridge1,
            bridge2,
            veth1,
            veth2,
            veth3,
            veth4,
            restore: RestoreState::default(),
        })
    }

    pub(super) async fn setenv_bridge(
        &mut self,
        handle: &mut Handle,
        proxy_ports: Option<&str>,
        listen_port: u16,
        safe: bool,
    ) -> Result<()> {
        let Gateway {
            mac_addr: gateway_mac,
            ip_addr: gateway_ip,
        } = try_get_default_gateway()?;
        if gateway_mac.octets().iter().all(|&octet| octet == 0) {
            return Err(anyhow!(
                "default gateway {} has an unresolved MAC address ({})",
                gateway_ip,
                gateway_mac
            ));
        }

        let gateway_ip_s = gateway_ip.to_string();
        let gateway_mac_s = gateway_mac.to_string();

        let save_dns = "cp /etc/resolv.conf /etc/resolv.conf.bak";
        let net: Ipv4Network = self
            .ip
            .parse()
            .context(format!("ip {} parsed error", self.ip))?;
        let net_ip32 = net.ip().to_string() + "/32";
        let rp_filter_br2 = format!("net.ipv4.conf.{}.rp_filter=0", self.bridge2);
        let rp_filter_v2 = format!("net.ipv4.conf.{}.rp_filter=0", self.veth2);
        let rp_filter_v3 = format!("net.ipv4.conf.{}.rp_filter=0", self.veth3);
        let arp_filter_br1 = format!("net.ipv4.conf.{}.arp_filter=1", self.bridge1);
        let arp_filter_v1 = format!("net.ipv4.conf.{}.arp_filter=1", self.veth1);
        let addresses = handle
            .address()
            .get()
            .execute()
            .try_collect::<Vec<_>>()
            .await?;
        self.restore.broadcast = ipv4_broadcast(&addresses, self.device_index, net)?;
        self.restore.baseline_routes = get_routes_noblock(handle).await?;
        execute(bash_c(save_dns))?;
        self.restore.dns_saved = true;
        execute(ip_netns_add(&self.netns))?;
        self.restore.namespace_created = true;
        execute(ip_link_add_bridge(&self.bridge1))?;
        self.restore.bridge_created = true;
        execute(ip_link_add_veth_peer(
            &self.veth1,
            None,
            &self.veth2,
            Some(&self.netns),
        ))?;
        self.restore.veth1_created = true;
        execute(ip_netns(&self.netns, ip_link_add_bridge(&self.bridge2)))?;
        execute(ip_link_add_veth_peer(
            &self.veth4,
            None,
            &self.veth3,
            Some(&self.netns),
        ))?;
        self.restore.veth4_created = true;
        let cmdvv = vec![
            ip_link_set_up(&self.bridge1),
            vec!["sysctl", "-w", &arp_filter_br1],
            vec!["sysctl", "-w", &arp_filter_v1],
            ip_link_set_up(&self.veth1),
            ip_netns(&self.netns, ip_link_set_up(&self.veth2)),
            ip_netns(&self.netns, ip_link_set_up(&self.bridge2)),
            ip_netns(&self.netns, ip_link_set_up(&self.veth3)),
            ip_link_set_up(&self.veth4),
            ip_link_set_master(&self.veth1, &self.bridge1),
            ip_netns(&self.netns, ip_link_set_master(&self.veth2, &self.bridge2)),
            ip_netns(&self.netns, ip_link_set_master(&self.veth3, &self.bridge2)),
            ip_netns(&self.netns, ip_link_set_up("lo")),
            // Enabling forwarding resets IPv4 sysctls, so do it before configuring the firewall.
            ip_netns(&self.netns, vec!["sysctl", "-w", "net.ipv4.ip_forward=1"]),
        ];
        execute_all(cmdvv)?;

        // Install the real rules before moving the application's address or
        // attaching its interface. The outer hook is inert until then.
        install_inner(
            &self.netns,
            &self.bridge2,
            proxy_ports,
            listen_port,
            safe.then_some(net),
        )?;
        let veth4_mac = get_interface(self.veth4.clone())?
            .mac
            .context("proxy veth has no MAC address")?;
        OuterNat::install(
            &mut self.restore.outer_nat,
            &self.netns,
            &self.device,
            self.device_index,
            veth4_mac,
        )?;
        let arp_filter = format!("/proc/sys/net/ipv4/conf/{}/arp_filter", self.device);
        let previous = std::fs::read_to_string(&arp_filter)?;
        if previous.trim() != "1" {
            std::fs::write(&arp_filter, "1")?;
            self.restore.arp_filter = Some(previous);
        }
        execute(ip_link_set_master(&self.device, &self.bridge1))?;

        self.restore.displaced_routes = get_routes_noblock(handle)
            .await?
            .into_iter()
            .filter(|route| route_uses_device(route, self.device_index))
            .collect();
        execute(ip_address("del", &self.ip, &self.device))?;
        self.restore.address_removed = true;
        self.restore.address_to_announce = Some(net.ip());
        self.restore.gateway = Some((gateway_ip_s.clone(), gateway_mac_s.clone()));
        let current = get_routes_noblock(handle).await?;
        retain_displaced_routes(&mut self.restore.displaced_routes, &current);

        let cmdvv = vec![
            self.add_address(&self.veth4),
            arp_set(&gateway_ip_s, &gateway_mac_s, &self.veth1),
            arp_set(&gateway_ip_s, &gateway_mac_s, &self.veth4),
            ip_netns(
                &self.netns,
                arp_set(&gateway_ip_s, &gateway_mac_s, &self.veth2),
            ),
            ip_netns(
                &self.netns,
                arp_set(&gateway_ip_s, &gateway_mac_s, &self.bridge2),
            ),
            ip_route_add("default", &gateway_ip_s, &self.veth4),
            ip_netns(
                &self.netns,
                ip_route_add("default", &gateway_ip_s, &self.bridge2),
            ),
            ip_netns(
                &self.netns,
                vec![
                    "ip",
                    "route",
                    "add",
                    &net_ip32,
                    "dev",
                    &self.bridge2,
                    "proto",
                    "kernel",
                ],
            ),
            ip_netns(
                &self.netns,
                vec!["sysctl", "-w", "net.ipv4.ip_nonlocal_bind=1"],
            ),
            ip_netns(&self.netns, vec!["sysctl", "-w", &rp_filter_br2]),
            ip_netns(&self.netns, vec!["sysctl", "-w", &rp_filter_v2]),
            ip_netns(&self.netns, vec!["sysctl", "-w", &rp_filter_v3]),
            ip_netns(
                &self.netns,
                vec!["sysctl", "-w", "net.ipv4.conf.lo.rp_filter=0"],
            ),
            ip_netns(
                &self.netns,
                vec!["sysctl", "-w", "net.ipv4.conf.all.rp_filter=0"],
            ),
            ip_netns(
                &self.netns,
                vec!["ip", "rule", "add", "fwmark", "1", "lookup", "100"],
            ),
            ip_netns(
                &self.netns,
                vec![
                    "ip",
                    "route",
                    "add",
                    "local",
                    "0.0.0.0/0",
                    "dev",
                    "lo",
                    "table",
                    "100",
                ],
            ),
        ];
        execute_all(cmdvv)?;
        execute_all(vec![ip_netns(
            &self.netns,
            arp_set(&net.ip().to_string(), &veth4_mac.to_string(), &self.bridge2),
        )])?;

        let veth4_index = get_interface(self.veth4.clone())?.index;
        let kernel_routes: Vec<_> = get_routes_noblock(handle)
            .await?
            .into_iter()
            .filter(|route| {
                (route_uses_device(route, veth4_index)
                    || route_uses_device(route, self.device_index))
                    && route.nlas.iter().any(|nla| {
                        matches!(nla, Nla::PrefSource(address) if address.as_slice() == net.ip().octets())
                    })
                    && route.nlas.iter().all(|nla| !matches!(nla, Nla::Gateway(_)))
            })
            .collect();
        for route in kernel_routes {
            if route_uses_device(&route, self.device_index) {
                self.restore.displaced_routes.push(route.clone());
            }
            del_routes(handle, route).await?;
        }
        Ok(())
    }

    fn add_address<'a>(&'a self, device: &'a str) -> Vec<&'a str> {
        ip_address_add(&self.ip, self.restore.broadcast.as_deref(), device)
    }

    pub async fn clear_bridge(&mut self, handle: &mut Handle) -> Result<()> {
        let mut errors = Vec::new();
        if let Some(nat) = &mut self.restore.outer_nat {
            match nat.clear() {
                Ok(()) => self.restore.outer_nat = None,
                Err(error) => errors.push(format!("remove outer NAT: {error:#}")),
            }
        }
        // Delete the veth pairs synchronously. Dropping the namespace first
        // races the kernel removing their peers during route restoration.
        cleanup_link(&mut self.restore.veth1_created, &self.veth1, &mut errors);
        cleanup_link(&mut self.restore.veth4_created, &self.veth4, &mut errors);
        if self.restore.namespace_created {
            if std::path::Path::new("/var/run/netns")
                .join(&self.netns)
                .exists()
            {
                cleanup_command(
                    &mut self.restore.namespace_created,
                    ip_netns_del(&self.netns),
                    &mut errors,
                );
            } else {
                self.restore.namespace_created = false;
            }
        }
        cleanup_link(&mut self.restore.bridge_created, &self.bridge1, &mut errors);
        if let Some(previous) = &self.restore.arp_filter {
            let path = format!("/proc/sys/net/ipv4/conf/{}/arp_filter", self.device);
            match std::fs::write(path, previous) {
                Ok(()) => self.restore.arp_filter = None,
                Err(error) => errors.push(format!("restore arp_filter: {error}")),
            }
        }
        if self.restore.address_removed {
            let already_restored = pnet::datalink::interfaces().iter().any(|interface| {
                interface.index == self.device_index
                    && interface.ips.iter().any(|ip| ip.to_string() == self.ip)
            });
            if already_restored {
                self.restore.address_removed = false;
            } else {
                let restore_address = async {
                    let address = self.ip.parse::<Ipv4Network>()?;
                    let before = get_routes_noblock(handle).await?;
                    execute(self.add_address(&self.device))?;
                    self.restore.address_removed = false;
                    self.restore.generated_address_route =
                        generated_address_route(&before, address, self.device_index);
                    Ok::<(), anyhow::Error>(())
                };
                if let Err(error) = restore_address.await {
                    errors.push(format!("restore interface address: {error:#}"));
                }
            }
        }
        if self.restore.dns_saved {
            cleanup_command(
                &mut self.restore.dns_saved,
                bash_c("cp /etc/resolv.conf.bak /etc/resolv.conf"),
                &mut errors,
            );
        }
        if let Err(error) =
            remove_generated_address_route(handle, &mut self.restore.generated_address_route).await
        {
            errors.push(format!("remove generated address route: {error:#}"));
        }
        if !self.restore.address_removed
            && self.restore.generated_address_route.is_none()
            && !self.restore.veth4_created
            && !self.restore.veth1_created
            && !self.restore.bridge_created
        {
            if let Err(error) = restore_routes(
                handle,
                &self.restore.baseline_routes,
                &mut self.restore.displaced_routes,
                &mut self.restore.restored_routes,
            )
            .await
            {
                errors.push(format!("{error:#}"));
            }
        }
        if let Some((ip, mac)) = self.restore.gateway.as_ref() {
            match execute(arp_set(ip, mac, &self.device)) {
                Ok(()) => self.restore.gateway = None,
                Err(error) => errors.push(format!("restore gateway neighbor: {error:#}")),
            }
        }
        if errors.is_empty() {
            self.announce_restored_address()?;
            Ok(())
        } else {
            Err(anyhow!(errors.join("; ")))
        }
    }

    fn announce_restored_address(&mut self) -> Result<()> {
        let Some(address) = self.restore.address_to_announce else {
            return Ok(());
        };
        let interface = Interface::new_by_name(&self.device)
            .context("original interface not found for recovery ARP")?;
        let raw = interface.get_raw_interface();
        ensure!(
            raw.index == self.device_index
                && raw.ips.iter().any(|ip| ip.ip() == IpAddr::V4(address)),
            "original interface {} does not have restored IPv4 address {}",
            self.device,
            address
        );
        let mac = raw.mac.context("original interface has no MAC address")?;
        gratuitous_arp(interface, address, mac.into())
            .context("announce restored interface address")?;
        self.restore.address_to_announce = None;
        Ok(())
    }
}

fn cleanup_command(pending: &mut bool, command: Vec<&str>, errors: &mut Vec<String>) {
    match execute(command) {
        Ok(()) => *pending = false,
        Err(error) => errors.push(format!("{error:#}")),
    }
}

fn cleanup_link(pending: &mut bool, name: &str, errors: &mut Vec<String>) {
    if !*pending {
        return;
    }
    if pnet::datalink::interfaces()
        .iter()
        .any(|interface| interface.name == name)
    {
        cleanup_command(pending, vec!["ip", "link", "delete", "dev", name], errors);
    } else {
        *pending = false;
    }
}

pub fn arp_set<'a>(ip: &'a str, mac: &'a str, device: &'a str) -> Vec<&'a str> {
    vec!["arp", "-s", ip, mac, "-i", device]
}

pub fn ip_netns_add(name: &str) -> Vec<&str> {
    vec!["ip", "netns", "add", name]
}

pub fn ip_netns_del(name: &str) -> Vec<&str> {
    vec!["ip", "netns", "delete", name]
}

pub fn ip_link_add_bridge(name: &str) -> Vec<&str> {
    vec!["ip", "link", "add", "name", name, "type", "bridge"]
}

pub fn bash_c(cmd: &str) -> Vec<&str> {
    vec!["sh", "-c", cmd]
}

pub fn ip_link_add_veth_peer<'a>(
    name1: &'a str,
    netns1: Option<&'a str>,
    name2: &'a str,
    netns2: Option<&'a str>,
) -> Vec<&'a str> {
    //ip link add p1 type veth peer p2 netns proxyns
    let mut cmd = vec!["ip", "link", "add", name1];
    if let Some(netns) = netns1 {
        cmd.extend_from_slice(&["netns", netns]);
    }
    cmd.extend_from_slice(&["type", "veth", "peer", name2]);
    if let Some(netns) = netns2 {
        cmd.extend_from_slice(&["netns", netns]);
    }
    cmd
}

pub fn ip_netns<'a>(netns: &'a str, cmdv: Vec<&'a str>) -> Vec<&'a str> {
    let mut cmd = vec!["ip", "netns", "exec", netns];
    cmd.extend_from_slice(cmdv.as_slice());
    cmd
}

pub fn ip_link_set_up(name: &str) -> Vec<&str> {
    vec!["ip", "link", "set", name, "up"]
}

pub fn ip_link_set_master<'a>(name: &'a str, master: &'a str) -> Vec<&'a str> {
    vec!["ip", "link", "set", name, "master", master]
}

pub fn ip_address<'a>(action: &'a str, address: &'a str, device: &'a str) -> Vec<&'a str> {
    vec!["ip", "address", action, address, "dev", device]
}

fn ip_address_add<'a>(
    address: &'a str,
    broadcast: Option<&'a str>,
    device: &'a str,
) -> Vec<&'a str> {
    match broadcast {
        Some(broadcast) => vec![
            "ip", "address", "add", address, "brd", broadcast, "dev", device,
        ],
        None => ip_address("add", address, device),
    }
}

pub fn ip_route_add<'a>(target: &'a str, gateway_ip: &'a str, device: &'a str) -> Vec<&'a str> {
    vec![
        "ip", "route", "add", target, "via", gateway_ip, "dev", device, "proto", "kernel", "onlink",
    ]
}

pub fn try_get_default_gateway() -> Result<Gateway> {
    let mut count = 5;
    while count > 0 {
        match default_net::get_default_gateway() {
            Ok(gateway) => return Ok(gateway),
            Err(e) => tracing::error!("{}", e),
        }
        count -= 1;
    }
    Err(anyhow!("tried 5 times but not get gateway"))
}

pub fn get_ipv4(device: &NetworkInterface) -> Option<String> {
    for ip in &device.ips {
        if let IpNetwork::V4(ipv4) = ip {
            return Some(ipv4.ip().to_string() + "/" + &ipv4.prefix().to_string());
        }
    }
    None
}

fn ipv4_broadcast(
    addresses: &[AddressMessage],
    index: u32,
    address: Ipv4Network,
) -> Result<Option<String>> {
    // IFA_ADDRESS can be the peer. Only IFA_LOCAL identifies our address.
    let entry = addresses
        .iter()
        .find(|entry| {
            entry.header.index == index
                && entry.header.family == libc::AF_INET as u8
                && entry.header.prefix_len == address.prefix()
                && entry.nlas.iter().any(|attr| {
                    matches!(attr, AddressNla::Local(ip) if ip.as_slice() == address.ip().octets())
                })
        })
        .with_context(|| format!("IPv4 address {address} not found on interface {index}"))?;
    for attr in &entry.nlas {
        if let AddressNla::Broadcast(bytes) = attr {
            let octets: [u8; 4] = bytes
                .as_slice()
                .try_into()
                .context("invalid IPv4 broadcast")?;
            return Ok(Some(Ipv4Addr::from(octets).to_string()));
        }
    }
    Ok(None)
}

pub fn execute_all(cmdvv: Vec<Vec<&str>>) -> Result<()> {
    for cmdv in cmdvv {
        execute(cmdv)?;
    }
    Ok(())
}

pub fn execute(cmdv: Vec<&str>) -> Result<()> {
    tracing::trace!("{:?}", cmdv);
    let (program, args) = match cmdv.split_first() {
        Some(parts) => parts,
        None => return Ok(()),
    };
    let out = Command::new(program)
        .args(args)
        .output()
        .context(format!("cmd output meet error : {:?}", cmdv))?;
    if !out.stdout.is_empty() {
        tracing::debug!("stdout : {}", String::from_utf8_lossy(&out.stdout));
    }
    if !out.stderr.is_empty() {
        tracing::debug!("stderr : {}", String::from_utf8_lossy(&out.stderr));
    }
    if !out.status.success() {
        return Err(anyhow!(
            "command {:?} failed with {}: {}",
            cmdv,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

pub fn get_interface(name: String) -> Result<NetworkInterface> {
    let interfaces = pnet::datalink::interfaces();
    for interface in interfaces {
        if interface.name == name {
            return Ok(interface);
        }
    }
    Err(anyhow!("no valid interface"))
}

pub fn get_default_interface() -> Result<NetworkInterface> {
    let default_interface = default_net::get_default_interface().map_err(|e| anyhow!(e))?;
    select_default_interface(pnet::datalink::interfaces(), default_interface.index)
}

fn select_default_interface(
    interfaces: Vec<NetworkInterface>,
    default_index: u32,
) -> Result<NetworkInterface> {
    for interface in interfaces {
        if interface.index == default_index
            && !interface.is_loopback()
            && interface.is_up()
            && interface
                .ips
                .iter()
                .any(|ip| matches!(ip, IpNetwork::V4(_)))
        {
            return Ok(interface);
        }
    }
    Err(anyhow!("no valid interface"))
}

#[cfg(test)]
mod tests {
    use pnet::datalink::NetworkInterface;

    use super::{
        cleanup_command, execute, execute_all, get_ipv4, ip_address_add, ip_link_add_veth_peer,
        ip_netns, ip_route_add, ipv4_broadcast, select_default_interface, AddressMessage,
        AddressNla,
    };

    fn ipv4_entry(nlas: Vec<AddressNla>) -> AddressMessage {
        let mut entry = AddressMessage::default();
        entry.header.family = libc::AF_INET as u8;
        entry.header.index = 2;
        entry.header.prefix_len = 24;
        entry.nlas = nlas;
        entry
    }

    #[test]
    fn broadcast_belongs_to_the_selected_local_ipv4() {
        let address = "192.0.2.4/24".parse().unwrap();
        let entries = [
            ipv4_entry(vec![
                AddressNla::Address(vec![192, 0, 2, 4]),
                AddressNla::Local(vec![192, 0, 2, 5]),
            ]),
            ipv4_entry(vec![
                AddressNla::Address(vec![192, 0, 2, 5]),
                AddressNla::Broadcast(vec![192, 0, 2, 99]),
                AddressNla::Local(vec![192, 0, 2, 4]),
            ]),
        ];
        assert_eq!(
            ipv4_broadcast(&entries, 2, address).unwrap().as_deref(),
            Some("192.0.2.99")
        );
        assert!(ipv4_broadcast(&entries, 1, address).is_err());
        assert!(ipv4_broadcast(&entries, 2, "192.0.2.4/25".parse().unwrap()).is_err());
    }

    #[test]
    fn missing_broadcast_is_distinct_from_invalid_broadcast() {
        let address = "192.0.2.4/24".parse().unwrap();
        let mut entries = [ipv4_entry(vec![AddressNla::Local(vec![192, 0, 2, 4])])];
        assert_eq!(ipv4_broadcast(&entries, 2, address).unwrap(), None);
        entries[0].nlas.push(AddressNla::Broadcast(vec![192, 0, 2]));
        assert!(ipv4_broadcast(&entries, 2, address).is_err());
    }

    #[test]
    fn ip_address_add_includes_broadcast_only_when_present() {
        assert_eq!(
            ip_address_add("192.0.2.4/24", Some("192.0.2.255"), "eth0"),
            [
                "ip",
                "address",
                "add",
                "192.0.2.4/24",
                "brd",
                "192.0.2.255",
                "dev",
                "eth0",
            ]
        );
        assert_eq!(
            ip_address_add("192.0.2.4/24", None, "eth0"),
            ["ip", "address", "add", "192.0.2.4/24", "dev", "eth0"]
        );
    }

    #[test]
    fn namespace_commands_keep_veth_endpoints_and_onlink_route_in_place() {
        let args = |cmd: &'static str| cmd.split_whitespace().collect::<Vec<_>>();
        assert_eq!(
            ip_link_add_veth_peer("a", Some("ns1"), "b", Some("ns2")),
            args("ip link add a netns ns1 type veth peer b netns ns2")
        );
        assert_eq!(
            ip_link_add_veth_peer("host", None, "peer0", Some("ns1")),
            args("ip link add host type veth peer peer0 netns ns1")
        );
        assert_eq!(
            ip_netns("ns1", ip_route_add("default", "192.0.2.1", "br0")),
            args(
                "ip netns exec ns1 ip route add default via 192.0.2.1 dev br0 proto kernel onlink"
            )
        );
    }

    #[test]
    fn ipv4_preserves_the_first_host_address_and_prefix() {
        let mut device = interface(1, "eth0", &["fe80::1/64"], 0);
        assert_eq!(get_ipv4(&device), None);
        device.ips.push("192.0.2.7/27".parse().unwrap());
        device.ips.push("198.51.100.1/24".parse().unwrap());
        assert_eq!(get_ipv4(&device).as_deref(), Some("192.0.2.7/27"));
    }

    #[test]
    fn execute_ignores_empty_command_and_reports_stderr() {
        execute(vec![]).unwrap();
        let error = execute(vec!["sh", "-c", "echo denied >&2; exit 1"]).unwrap_err();
        assert!(error.to_string().ends_with("denied\n"));
    }

    #[test]
    fn execute_all_stops_at_the_first_failure() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let log = path.to_str().unwrap();
        let result = execute_all(vec![
            vec!["sh", "-c", r#"echo first >> "$1""#, "sh", log],
            vec!["sh", "-c", r#"echo second >> "$1"; exit 1"#, "sh", log],
            vec!["sh", "-c", r#"echo third >> "$1""#, "sh", log],
        ]);
        let output = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(result.is_err());
        assert_eq!(output, "first\nsecond\n");
    }

    #[test]
    fn command_failure_without_stderr_is_not_success() {
        let error = execute(vec!["sh", "-c", "exit 7"]).unwrap_err();
        assert!(error.to_string().contains("exit status: 7"), "{:#}", error);
        execute(vec!["sh", "-c", "printf warning >&2"]).unwrap();
    }

    #[test]
    fn failed_cleanup_keeps_its_receipt_for_retry() {
        let mut pending = true;
        let mut errors = Vec::new();
        cleanup_command(&mut pending, vec!["sh", "-c", "exit 7"], &mut errors);
        assert!(pending);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("exit status: 7"));
        cleanup_command(&mut pending, vec!["sh", "-c", "exit 0"], &mut errors);
        assert!(!pending);
        assert_eq!(errors.len(), 1);
    }

    fn interface(index: u32, name: &str, ips: &[&str], flags: u32) -> NetworkInterface {
        NetworkInterface {
            name: name.into(),
            description: String::new(),
            index,
            mac: None,
            ips: ips.iter().map(|ip| ip.parse().unwrap()).collect(),
            flags,
        }
    }

    #[test]
    fn select_interface_skips_ipv6_only_interface() {
        let up = libc::IFF_UP as u32;
        let selected = select_default_interface(
            vec![
                interface(1, "eth0", &["fe80::1/64"], up),
                interface(2, "veth", &["192.0.2.4/24"], up),
            ],
            2,
        )
        .unwrap();
        assert_eq!(selected.name, "veth");
        assert_eq!(selected.ips, vec!["192.0.2.4/24".parse().unwrap()]);
    }

    #[test]
    fn select_default_interface_is_independent_of_inventory_order() {
        let up = libc::IFF_UP as u32;
        let secondary = interface(2, "secondary", &["198.51.100.2/24"], up);
        let original = interface(1, "eth0", &["fe80::1/64"], up);
        let active = interface(3, "veth", &["192.0.2.4/24"], up);
        for interfaces in [
            vec![secondary.clone(), original.clone(), active.clone()],
            vec![active, secondary, original],
        ] {
            let selected = select_default_interface(interfaces, 3).unwrap();
            assert_eq!(selected.name, "veth");
            assert_eq!(selected.index, 3);
            assert_eq!(selected.ips, vec!["192.0.2.4/24".parse().unwrap()]);
        }
    }

    #[test]
    fn select_interface_accepts_dual_stack_default_interface() {
        let selected = select_default_interface(
            vec![interface(
                1,
                "eth0",
                &["192.0.2.4/24", "fe80::1/64"],
                libc::IFF_UP as u32,
            )],
            1,
        )
        .unwrap();
        assert_eq!(selected.name, "eth0");
        assert_eq!(
            selected.ips,
            vec![
                "192.0.2.4/24".parse().unwrap(),
                "fe80::1/64".parse().unwrap()
            ]
        );
    }

    #[test]
    fn select_interface_does_not_fall_back_to_secondary_interface() {
        let up = libc::IFF_UP as u32;
        let secondary = interface(2, "secondary", &["198.51.100.2/24"], up);
        for interfaces in [
            vec![
                interface(1, "down", &["192.0.2.1/24"], 0),
                secondary.clone(),
            ],
            vec![
                interface(1, "lo", &["127.0.0.1/8"], up | libc::IFF_LOOPBACK as u32),
                secondary.clone(),
            ],
            vec![interface(1, "eth0", &["fe80::1/64"], up), secondary.clone()],
            vec![secondary],
        ] {
            let err = select_default_interface(interfaces, 1).unwrap_err();
            assert_eq!(err.to_string(), "no valid interface");
        }
    }
}
