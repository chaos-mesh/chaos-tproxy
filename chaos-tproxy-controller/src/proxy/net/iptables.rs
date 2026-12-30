use pnet::ipnetwork::Ipv4Network;

use crate::proxy::net::bridge::ip_netns;

// Only used in our private netns. Commit the whole mangle table at once,
// so a missing match or target cannot leave half of DIVERT installed.
pub(super) fn restore_ipv4(
    proxy_ports: Option<&[u16]>,
    listen_port: u16,
    safe_subnet: Option<Ipv4Network>,
) -> String {
    let bypass = safe_subnet
        .map(|net| {
            let subnet = format!("{}/{}", net.network(), net.prefix());
            format!(
                "-A PREROUTING -p tcp -s {subnet} --dport 1:1025 -j ACCEPT\n\
                 -A PREROUTING -p tcp -d {subnet} --sport 1:1025 -j ACCEPT\n"
            )
        })
        .unwrap_or_default();
    let mut rules = format!(
        "*mangle\n\
         :DIVERT - [0:0]\n\
         {bypass}-A PREROUTING -p tcp -m socket -j DIVERT\n\
         -A DIVERT -j MARK --set-mark 1\n\
         -A DIVERT -j ACCEPT\n"
    );
    let mut append = |ports: Option<&[u16]>| {
        rules.push_str("-A PREROUTING -p tcp ");
        if let Some(ports) = ports {
            let ports = ports.iter().map(u16::to_string).collect::<Vec<_>>();
            rules.push_str(&format!("-m multiport --dports {} ", ports.join(",")));
        }
        rules.push_str(&format!(
            "-j TPROXY --tproxy-mark 0x1/0x1 --on-port {listen_port}\n"
        ));
    };
    // xt_multiport accepts at most 15 ports per match.
    match proxy_ports {
        Some(ports) if !ports.is_empty() => {
            for chunk in ports.chunks(15) {
                append(Some(chunk));
            }
        }
        _ => append(proxy_ports),
    }
    rules.push_str("COMMIT\n");
    rules
}

pub(super) fn legacy_broute(netns: &str) -> Vec<&str> {
    ip_netns(
        netns,
        vec![
            "ebtables-legacy",
            "-t",
            "broute",
            "-A",
            "BROUTING",
            "-p",
            "IPv4",
            "--ip-proto",
            "6",
            "--ip-dport",
            "!",
            "22",
            "--ip-sport",
            "!",
            "22",
            "-j",
            "redirect",
            "--redirect-target",
            "DROP",
        ],
    )
}

#[derive(Debug)]
pub(super) struct OuterNatChain {
    pub chain: String,
    pub device: String,
    pub linked: bool,
}

impl OuterNatChain {
    pub fn create_command(chain: &str) -> Vec<&str> {
        vec!["ebtables-legacy", "-t", "nat", "-N", chain]
    }

    pub fn append_dnat<'a>(&'a self, destination_mac: &'a str) -> Vec<&'a str> {
        vec![
            "ebtables-legacy",
            "-t",
            "nat",
            "-A",
            &self.chain,
            "-j",
            "dnat",
            "--to-dst",
            destination_mac,
            "--dnat-target",
            "ACCEPT",
        ]
    }

    pub fn append_jump(&self) -> Vec<&str> {
        self.jump_command("-A")
    }

    pub fn delete_jump(&self) -> Vec<&str> {
        self.jump_command("-D")
    }

    pub fn flush(&self) -> Vec<&str> {
        vec!["ebtables-legacy", "-t", "nat", "-F", &self.chain]
    }

    pub fn delete_chain(&self) -> Vec<&str> {
        vec!["ebtables-legacy", "-t", "nat", "-X", &self.chain]
    }

    fn jump_command<'a>(&'a self, operation: &'a str) -> Vec<&'a str> {
        vec![
            "ebtables-legacy",
            "-t",
            "nat",
            operation,
            "PREROUTING",
            "-i",
            &self.device,
            "-j",
            &self.chain,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_broute_bypasses_ssh_in_both_directions() {
        assert_eq!(
            legacy_broute("ns1"),
            "ip netns exec ns1 ebtables-legacy -t broute -A BROUTING -p IPv4 --ip-proto 6 \
             --ip-dport ! 22 --ip-sport ! 22 -j redirect --redirect-target DROP"
                .split_whitespace()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn multiport_rules_split_at_fifteen_ports_in_one_transaction() {
        let ports: Vec<_> = (1..=16).collect();
        let first = "*mangle\n\
                     :DIVERT - [0:0]\n\
                     -A PREROUTING -p tcp -m socket -j DIVERT\n\
                     -A DIVERT -j MARK --set-mark 1\n\
                     -A DIVERT -j ACCEPT\n\
                     -A PREROUTING -p tcp -m multiport --dports 1,2,3,4,5,6,7,8,9,10,11,12,13,14,15 \
                     -j TPROXY --tproxy-mark 0x1/0x1 --on-port 12345\n";
        let last = "-A PREROUTING -p tcp -m multiport --dports 16 \
                    -j TPROXY --tproxy-mark 0x1/0x1 --on-port 12345\n";
        assert_eq!(
            restore_ipv4(Some(&ports[..15]), 12345, None),
            format!("{first}COMMIT\n")
        );
        assert_eq!(
            restore_ipv4(Some(&ports), 12345, None),
            format!("{first}{last}COMMIT\n")
        );
        assert!(restore_ipv4(Some(&[]), 12345, None).contains("--dports  -j TPROXY"));
    }

    #[test]
    fn iptables_restore_preserves_bypass_and_port_selection() {
        let net = "192.0.2.4/24".parse().unwrap();
        let rules = restore_ipv4(Some(&[80, 8080]), 12345, Some(net));
        assert!(rules.contains(
            "-s 192.0.2.0/24 --dport 1:1025 -j ACCEPT\n\
             -A PREROUTING -p tcp -d 192.0.2.0/24 --sport 1:1025 -j ACCEPT\n\
             -A PREROUTING -p tcp -m socket -j DIVERT"
        ));
        assert!(rules.contains("--dports 80,8080 -j TPROXY"));
        assert!(rules.ends_with("COMMIT\n"));
        assert!(!restore_ipv4(None, 12345, None).contains("multiport"));
    }

    #[test]
    fn legacy_outer_nat_uses_a_dedicated_chain() {
        let chain = OuterNatChain {
            chain: "tproxy-owned-ns".into(),
            device: "eth0".into(),
            linked: false,
        };
        assert_eq!(
            OuterNatChain::create_command(&chain.chain),
            ["ebtables-legacy", "-t", "nat", "-N", &chain.chain]
        );
        assert_eq!(
            chain.append_dnat("02:00:00:00:00:04"),
            [
                "ebtables-legacy",
                "-t",
                "nat",
                "-A",
                &chain.chain,
                "-j",
                "dnat",
                "--to-dst",
                "02:00:00:00:00:04",
                "--dnat-target",
                "ACCEPT"
            ]
        );
        assert_eq!(
            chain.append_jump(),
            [
                "ebtables-legacy",
                "-t",
                "nat",
                "-A",
                "PREROUTING",
                "-i",
                "eth0",
                "-j",
                &chain.chain
            ]
        );
    }

    #[test]
    fn cleanup_commands_target_only_the_owned_chain_and_jump() {
        let chain = OuterNatChain {
            chain: "tproxy-owned-ns".into(),
            device: "eth0".into(),
            linked: true,
        };
        assert_eq!(
            chain.delete_jump(),
            [
                "ebtables-legacy",
                "-t",
                "nat",
                "-D",
                "PREROUTING",
                "-i",
                "eth0",
                "-j",
                "tproxy-owned-ns"
            ]
        );
        assert_eq!(
            chain.flush(),
            ["ebtables-legacy", "-t", "nat", "-F", "tproxy-owned-ns"]
        );
        assert_eq!(
            chain.delete_chain(),
            ["ebtables-legacy", "-t", "nat", "-X", "tproxy-owned-ns"]
        );
    }
}
