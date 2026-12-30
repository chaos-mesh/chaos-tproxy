use std::collections::BTreeSet;
use std::io::{ErrorKind, Write};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use pnet::datalink::MacAddr;
use pnet::ipnetwork::Ipv4Network;

use super::bridge::{execute, ip_netns};
use super::iptables::{legacy_broute, restore_ipv4, OuterNatChain};

// Only the outer rules outlive the proxy netns. Record ownership immediately
// after creating them, including a legacy chain not yet linked to PREROUTING.
#[derive(Debug)]
pub(super) enum OuterNat {
    Nft(String),
    Legacy(OuterNatChain),
}

impl OuterNat {
    pub(super) fn install(
        state: &mut Option<Self>,
        netns: &str,
        device: &str,
        index: u32,
        mac: MacAddr,
    ) -> Result<()> {
        anyhow::ensure!(state.is_none(), "outer NAT already installed");
        let table = format!("cm_tproxy_{}", netns.replace('-', "_"));
        // veth4 is on the far side of both bridges. Its unicast frames must
        // stay in the forwarding path, just as with ebt_dnat. Match by index
        // so the interface name never becomes part of an nft program.
        let rules = format!(
            "create table bridge {table}\n\
             add chain bridge {table} pre {{ type filter hook prerouting priority -300; policy accept; }}\n\
             add rule bridge {table} pre meta iif {index} ether daddr set {mac} meta pkttype set other accept\n"
        );
        if install_batch(None, "nft", &["-f", "-"], &rules)?.is_none() {
            *state = Some(Self::Nft(table));
            return Ok(());
        }

        let name = format!("tproxy-{netns}");
        execute(OuterNatChain::create_command(&name))?;
        let mut chain = OuterNatChain {
            chain: name,
            device: device.to_owned(),
            linked: false,
        };
        let result =
            execute(chain.append_dnat(&mac.to_string())).and_then(|_| execute(chain.append_jump()));
        chain.linked = result.is_ok();
        *state = Some(Self::Legacy(chain));
        result
    }

    pub(super) fn clear(&mut self) -> Result<()> {
        match self {
            Self::Nft(table) => {
                let out = Command::new("nft")
                    .args(["delete", "table", "bridge", table])
                    .env("LC_ALL", "C")
                    .output()?;
                let stderr = String::from_utf8_lossy(&out.stderr);
                if out.status.success() || stderr.contains("No such file or directory") {
                    Ok(())
                } else {
                    bail!(
                        "delete nft table {table} failed with {}: {stderr}",
                        out.status
                    )
                }
            }
            Self::Legacy(chain) => {
                if chain.linked {
                    execute(chain.delete_jump())?;
                    chain.linked = false;
                }
                execute(chain.flush())?;
                execute(chain.delete_chain())
            }
        }
    }
}

fn parse_proxy_ports(proxy_ports: Option<&str>) -> Result<Option<Vec<u16>>> {
    let Some(ports) = proxy_ports else {
        return Ok(None);
    };
    // An empty list must never turn into a catch-all TCP rule.
    let ports = ports
        .split(',')
        .map(str::parse::<u16>)
        .collect::<Result<BTreeSet<_>, _>>()
        .context("invalid proxy port")?;
    Ok(Some(ports.into_iter().collect()))
}

fn nft_ipv4(
    proxy_ports: Option<&[u16]>,
    listen_port: u16,
    safe_subnet: Option<Ipv4Network>,
) -> String {
    let safe = match safe_subnet {
        Some(net) => {
            let subnet = format!("{}/{}", net.network(), net.prefix());
            format!(
                "ip saddr {subnet} tcp dport 1-1025 accept\n\
                 ip daddr {subnet} tcp sport 1-1025 accept\n"
            )
        }
        None => String::new(),
    };
    let selector = match proxy_ports {
        Some(ports) => {
            let ports = ports.iter().map(u16::to_string).collect::<Vec<_>>();
            format!("tcp dport {{{}}}", ports.join(", "))
        }
        None => "ip protocol tcp".into(),
    };

    // xt_socket excludes wildcard listeners but includes request and TIME_WAIT
    // sockets, for which nft's wildcard expression skips the rest of the rule.
    // nft tproxy also skips to the next rule on failure, where xt_TPROXY drops.
    format!(
        "table ip cm_tproxy {{\n\
            chain divert {{\n\
                socket wildcard 1 return\n\
                socket transparent {{ 0, 1 }} meta mark set 1 accept\n\
            }}\n\
            chain intercept {{\n\
                meta l4proto tcp tproxy to :{listen_port} meta mark set meta mark | 1 accept\n\
                drop\n\
            }}\n\
            chain prerouting {{\n\
                type filter hook prerouting priority mangle; policy accept;\n\
                {safe}ip protocol tcp jump divert\n\
                {selector} jump intercept\n\
            }}\n\
        }}\n"
    )
}

fn bridge_mac(netns: &str, bridge: &str) -> Result<MacAddr> {
    let out = Command::new("ip")
        .args(["-n", netns, "-j", "link", "show", "dev", bridge])
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "read proxy bridge: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let links: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    links[0]["address"]
        .as_str()
        .context("missing proxy bridge MAC")?
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid proxy bridge MAC"))
}

pub(super) fn install_inner(
    netns: &str,
    bridge: &str,
    proxy_ports: Option<&str>,
    listen_port: u16,
    safe_subnet: Option<Ipv4Network>,
) -> Result<()> {
    let ports = parse_proxy_ports(proxy_ports)?;
    let ipv4 = nft_ipv4(ports.as_deref(), listen_port, safe_subnet);
    if let Some(nft) = install_batch(Some(netns), "nft", &["-f", "-"], &ipv4)? {
        // A kernel can support xt matches and targets without their native
        // nft equivalents. Use one mangle transaction per attempted backend.
        let rules = restore_ipv4(ports.as_deref(), listen_port, safe_subnet);
        if let Some(compat) = install_batch(Some(netns), "iptables-nft-restore", &[], &rules)? {
            if let Some(legacy) =
                install_batch(Some(netns), "iptables-legacy-restore", &[], &rules)?
            {
                bail!(
                    "no supported IPv4 socket and TPROXY backend in the proxy namespace: \
                     nft: {}; iptables-nft-restore: {}; iptables-legacy-restore: {}",
                    nft,
                    compat,
                    legacy
                );
            }
        }
    }

    // The bridge selects its MAC when its ports are attached. Deliver matched
    // frames to its local FDB entry instead of relying on the broute extension.
    let mac = bridge_mac(netns, bridge)?;
    // Keep the port checks in separate rules. nft can combine adjacent
    // inequalities into a single comparison of the source/destination pair.
    let rules = format!(
        "create table bridge cm_tproxy\n\
         add chain bridge cm_tproxy pre {{ type filter hook prerouting priority -310; policy accept; }}\n\
         add rule bridge cm_tproxy pre ether type ip ip protocol tcp tcp sport 22 accept\n\
         add rule bridge cm_tproxy pre ether type ip ip protocol tcp tcp dport != 22 \
             ether daddr set {mac} meta pkttype set host accept\n"
    );
    if install_batch(Some(netns), "nft", &["-f", "-"], &rules)?.is_some() {
        return execute(legacy_broute(netns));
    }

    // Keep TPROXY on the IP receive path. br_netfilter would run it early,
    // before local delivery drops the assigned socket. Only touch our netns.
    execute(ip_netns(
        netns,
        vec!["sysctl", "-e", "-w", "net.bridge.bridge-nf-call-iptables=0"],
    ))?;
    // Forwarded traffic can enter and leave through the same bridge.
    let redirects = format!("net.ipv4.conf.{bridge}.send_redirects=0");
    execute(ip_netns(
        netns,
        vec![
            "sysctl",
            "-w",
            "net.ipv4.conf.all.send_redirects=0",
            &redirects,
        ],
    ))
}

// nft and single-table iptables-restore batches commit atomically. A failed
// capability check leaves no partial chains to clean up before falling back.
fn install_batch(
    netns: Option<&str>,
    tool: &str,
    args: &[&str],
    rules: &str,
) -> Result<Option<String>> {
    let mut cmd = if let Some(ns) = netns {
        let mut ip = Command::new("ip");
        ip.args(["netns", "exec", ns, tool]);
        ip
    } else {
        Command::new(tool)
    };
    let mut child = match cmd
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound && netns.is_none() => {
            return Ok(Some("not found".into()));
        }
        Err(e) => return Err(e).with_context(|| format!("start {tool}")),
    };
    let write = child.stdin.take().unwrap().write_all(rules.as_bytes());
    let out = child.wait_with_output()?;
    if out.status.success() {
        write?;
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if unsupported(&stderr) {
        tracing::debug!(tool, %stderr, "firewall backend unavailable");
        return Ok(Some(stderr.trim().to_owned()));
    }
    bail!("{tool} failed with {}: {stderr}", out.status);
}

fn unsupported(message: &str) -> bool {
    if message.contains("Operation not permitted") || message.contains("Permission denied") {
        return false;
    }
    [
        "Could not fetch rule set generation id: Invalid argument",
        "Operation not supported",
        "Protocol not supported",
        "Address family not supported",
        "No such file or directory",
        "Table does not exist",
    ]
    .iter()
    .any(|reason| message.contains(reason))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::PathBuf;
    use std::{env, fs};

    use super::*;

    #[test]
    fn nft_safe_subnet_bypasses_socket_and_port_rules_in_both_directions() {
        let ports = parse_proxy_ports(Some("8080,80,8080")).unwrap();
        let net = "192.0.2.4/24".parse().unwrap();
        let rules = nft_ipv4(ports.as_deref(), 12345, Some(net));
        assert!(rules.contains(
            "ip saddr 192.0.2.0/24 tcp dport 1-1025 accept\n\
             ip daddr 192.0.2.0/24 tcp sport 1-1025 accept\n\
             ip protocol tcp jump divert\n\
             tcp dport {80, 8080} jump intercept"
        ));
    }

    #[test]
    fn nft_diverts_sockets_and_drops_failed_interceptions() {
        let rules = nft_ipv4(None, 12345, None);
        assert!(!rules.contains("1-1025"));
        assert!(rules.contains("ip protocol tcp jump intercept"));
        assert!(rules.contains(
            "socket wildcard 1 return\n\
             socket transparent { 0, 1 } meta mark set 1 accept"
        ));
        assert!(rules.contains("tproxy to :12345 meta mark set meta mark | 1 accept\ndrop"));
    }

    #[test]
    fn rejects_empty_or_malformed_ports() {
        for invalid in ["", "8080,", "65536", "abc"] {
            assert!(parse_proxy_ports(Some(invalid)).is_err());
        }
    }

    #[test]
    fn fall_back_only_when_the_backend_is_unavailable() {
        assert!(unsupported(
            "Error: Could not process rule: Operation not supported"
        ));
        assert!(unsupported(
            "Cannot exec \"nft\": No such file or directory"
        ));
        for error in [
            "Operation not permitted",
            "Permission denied\nNo such file or directory",
            "File exists",
            "syntax error",
            "No space left on device",
        ] {
            assert!(!unsupported(error));
        }
    }

    struct PathGuard(PathBuf);

    impl Drop for PathGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Only the child sees the shims. Never change the parallel test runner's
    // PATH or let a missing shim fall through to a real firewall command.
    fn with_shims(test: fn()) {
        if let Some(dir) = env::var_os("TPROXY_TEST_SHIMS") {
            assert_eq!(env::current_dir().unwrap(), fs::canonicalize(&dir).unwrap());
            assert_eq!(env::var_os("PATH"), Some(dir));
            return test();
        }
        let dir = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let _guard = PathGuard(dir.clone());
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .current_dir(&dir)
            .env("TPROXY_TEST_SHIMS", &dir)
            .env("PATH", &dir)
            .output()
            .unwrap();
        assert!(
            output.status.success() && dir.join("calls").exists(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn shim(name: &str, body: &str) {
        let script = format!("#!/bin/sh\nset -eu\necho \"{name} $*\" >> calls\n{body}\n");
        fs::write(name, script).unwrap();
        fs::set_permissions(name, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn take_calls() -> String {
        let log = fs::read_to_string("calls").unwrap();
        fs::write("calls", "").unwrap();
        log
    }

    fn reject_batch(tool: &str, reason: &str) {
        shim(
            tool,
            &format!("/bin/cat >/dev/null; echo '{reason}' >&2; exit 1"),
        );
    }

    fn reject_nft_table(table: &str) {
        shim(
            "nft",
            &format!(
                r#"
            /bin/cat > batch
            read -r first < batch
            if [ "$first" = '{table}' ]; then
                echo 'Operation not supported' >&2
                exit 1
            fi"#
            ),
        );
    }

    fn install_outer(state: &mut Option<OuterNat>) -> Result<()> {
        OuterNat::install(
            state,
            "ns-1",
            "eth0",
            7,
            "02:00:00:00:00:04".parse().unwrap(),
        )
    }

    #[test]
    fn native_outer_nat_owns_one_table_and_tolerates_missing_table_on_clear() {
        with_shims(|| {
            shim("nft", "/bin/cat > rules");
            let mut state = None;
            install_outer(&mut state).unwrap();
            assert!(matches!(&state, Some(OuterNat::Nft(table)) if table == "cm_tproxy_ns_1"));
            let rules = fs::read_to_string("rules").unwrap();
            assert!(rules.contains("meta iif 7 ether daddr set 02:00:00:00:00:04"));
            assert_eq!(
                install_outer(&mut state).unwrap_err().to_string(),
                "outer NAT already installed"
            );
            let mut nat = state.unwrap();
            nat.clear().unwrap();
            assert_eq!(
                take_calls(),
                "nft -f -\nnft delete table bridge cm_tproxy_ns_1\n"
            );
            shim("nft", "echo 'No such file or directory' >&2; exit 1");
            nat.clear().unwrap();
            shim("nft", "echo 'Permission denied' >&2; exit 1");
            assert!(nat
                .clear()
                .unwrap_err()
                .to_string()
                .contains("Permission denied"));
        });
    }

    #[test]
    fn permission_errors_stop_backend_selection() {
        with_shims(|| {
            reject_batch("nft", "Permission denied");
            shim("ebtables-legacy", "exit 0");
            let mut state = None;
            assert!(install_outer(&mut state)
                .unwrap_err()
                .to_string()
                .contains("Permission denied"));
            assert!(state.is_none());
            assert_eq!(take_calls(), "nft -f -\n");

            assert!(inner()
                .unwrap_err()
                .to_string()
                .contains("Permission denied"));
            assert_eq!(take_calls(), "ip netns exec ns1 nft -f -\nnft -f -\n");
        });
    }

    const FLUSH_AND_DELETE: &str = "ebtables-legacy -t nat -F tproxy-ns-1\n\
                                    ebtables-legacy -t nat -X tproxy-ns-1\n";

    #[test]
    fn legacy_clear_retries_failed_unlink_before_deleting_the_chain() {
        with_shims(|| {
            // No nft executable on the isolated PATH.
            shim("ebtables-legacy", r#"if [ "$3" = -D ]; then exit 1; fi"#);
            let mut state = None;
            install_outer(&mut state).unwrap();
            let mut nat = state.unwrap();
            assert!(matches!(&nat, OuterNat::Legacy(chain) if chain.linked));
            assert!(nat.clear().is_err());
            let unlink = "ebtables-legacy -t nat -D PREROUTING -i eth0 -j tproxy-ns-1\n";
            assert!(take_calls().ends_with(unlink));
            shim("ebtables-legacy", "exit 0");
            nat.clear().unwrap();
            assert_eq!(take_calls(), format!("{unlink}{FLUSH_AND_DELETE}"));
        });
    }

    #[test]
    fn failed_jump_install_only_cleans_up_the_unlinked_chain() {
        with_shims(|| {
            reject_batch("nft", "Operation not supported");
            shim(
                "ebtables-legacy",
                r#"if [ "$4" = PREROUTING ]; then exit 1; fi"#,
            );
            let mut state = None;
            assert!(install_outer(&mut state).is_err());
            let mut nat = state.unwrap();
            assert!(matches!(&nat, OuterNat::Legacy(chain) if !chain.linked));
            assert!(take_calls().ends_with("-A PREROUTING -i eth0 -j tproxy-ns-1\n"));
            nat.clear().unwrap();
            assert_eq!(take_calls(), FLUSH_AND_DELETE);
        });
    }

    fn inner() -> Result<()> {
        shim(
            "ip",
            r#"
            if [ "$1" = -n ]; then
                echo '[{"address":"02:00:00:00:00:04"}]'
            else
                shift 3
                exec "$@"
            fi"#,
        );
        shim("sysctl", "exit 0");
        install_inner("ns1", "br0", Some("80,443"), 12345, None)
    }

    #[test]
    fn native_inner_installs_ipv4_and_bridge_rules_before_sysctls() {
        with_shims(|| {
            shim("nft", "/bin/cat >> rules");
            inner().unwrap();
            let rules = fs::read_to_string("rules").unwrap();
            assert!(rules.contains("tcp dport {80, 443} jump intercept"));
            assert!(rules.contains("ether daddr set 02:00:00:00:00:04 meta pkttype set host"));
            let log = take_calls();
            let commands: Vec<_> = log.lines().filter(|line| line.starts_with("ip ")).collect();
            assert_eq!(commands, [
                "ip netns exec ns1 nft -f -",
                "ip -n ns1 -j link show dev br0",
                "ip netns exec ns1 nft -f -",
                "ip netns exec ns1 sysctl -e -w net.bridge.bridge-nf-call-iptables=0",
                "ip netns exec ns1 sysctl -w net.ipv4.conf.all.send_redirects=0 net.ipv4.conf.br0.send_redirects=0",
            ]);
        });
    }

    #[test]
    fn ipv4_fallback_prefers_compat_then_legacy_and_reports_all_failures() {
        with_shims(|| {
            reject_nft_table("table ip cm_tproxy {");
            shim("iptables-nft-restore", "/bin/cat > compat");
            inner().unwrap();
            let rules = fs::read_to_string("compat").unwrap();
            assert!(rules.contains("--dports 80,443 -j TPROXY"));
            assert!(!take_calls().contains("legacy"));

            reject_batch("iptables-nft-restore", "Protocol not supported");
            shim("iptables-legacy-restore", "/bin/cat > legacy");
            inner().unwrap();
            assert_eq!(fs::read_to_string("legacy").unwrap(), rules);

            reject_batch("iptables-legacy-restore", "Table does not exist");
            let error = inner().unwrap_err().to_string();
            assert!(error.contains("nft: Operation not supported"));
            assert!(error.contains("iptables-nft-restore: Protocol not supported"));
            assert!(error.contains("iptables-legacy-restore: Table does not exist"));
        });
    }

    #[test]
    fn bridge_fallback_uses_broute_without_sysctl() {
        with_shims(|| {
            reject_nft_table("create table bridge cm_tproxy");
            shim("ebtables-legacy", "exit 0");
            inner().unwrap();
            let log = take_calls();
            assert!(log.contains("ip netns exec ns1 ebtables-legacy -t broute"));
            assert!(!log.contains("sysctl"));
        });
    }

    #[test]
    fn bridge_mac_rejects_command_failure_and_bad_link_data() {
        with_shims(|| {
            for (script, message) in [
                ("echo failed >&2; exit 1", "read proxy bridge: failed"),
                ("echo '[{}]'", "missing proxy bridge MAC"),
                (r#"echo '[{"address":"bad"}]'"#, "invalid proxy bridge MAC"),
            ] {
                shim("ip", script);
                let error = bridge_mac("ns1", "br0").unwrap_err();
                assert!(error.to_string().contains(message), "{}", error);
            }
        });
    }
}
