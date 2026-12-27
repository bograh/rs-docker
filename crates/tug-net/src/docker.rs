//! Coexistence with Docker's firewall.
//!
//! Docker sets the iptables `FORWARD` policy to `DROP` and loads
//! `br_netfilter`, so bridged and routed traffic on tug's bridge would be
//! dropped no matter what tug's own nft table says: an accept in one table
//! does not override a drop in another. Docker's documented hook for this is
//! the `DOCKER-USER` chain. When that chain exists, tug inserts two rules for
//! its own bridge there:
//! - `-i <bridge> -j ACCEPT` covers container egress and container-to-container traffic.
//! - `-o <bridge> --ctstate RELATED,ESTABLISHED,DNAT -j ACCEPT` covers replies and published ports.
//!
//! Nothing else is touched. Everything here is best effort: a host without
//! iptables or without Docker simply has nothing to do.

use std::process::{Command, Stdio};

const CHAIN: &str = "DOCKER-USER";

fn rules(bridge: &str) -> [Vec<&str>; 2] {
    [
        vec!["-i", bridge, "-j", "ACCEPT"],
        vec!["-o", bridge, "-m", "conntrack", "--ctstate", "RELATED,ESTABLISHED,DNAT", "-j", "ACCEPT"],
    ]
}

/// Runs `iptables -w 5 <op> DOCKER-USER <rule>`; `true` on exit status 0.
fn iptables(op: &str, rule: &[&str]) -> bool {
    Command::new("iptables")
        .args(["-w", "5", op, CHAIN])
        .args(rule)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn chain_exists() -> bool {
    iptables("-S", &[])
}

/// Lets `bridge` traffic through Docker's `FORWARD` drop policy, if Docker's
/// chain is present. Idempotent.
pub fn allow(bridge: &str) {
    if !chain_exists() {
        return;
    }
    for rule in rules(bridge) {
        if !iptables("-C", &rule) && !iptables("-I", &rule) {
            tracing::warn!(bridge, chain = CHAIN, "cannot add a forward accept rule; Docker may drop bridge traffic");
        }
    }
}

/// Removes every rule [`allow`] added for `bridge`.
pub fn revoke(bridge: &str) {
    if !chain_exists() {
        return;
    }
    for rule in rules(bridge) {
        // `-D` deletes one match at a time; bounded so a broken binary can't loop forever.
        for _ in 0..16 {
            if !iptables("-D", &rule) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_name_only_the_given_bridge() {
        let rules = rules("tugt0");
        assert_eq!(rules[0], ["-i", "tugt0", "-j", "ACCEPT"]);
        assert_eq!(rules[1][..2], ["-o", "tugt0"]);
        assert!(rules[1].contains(&"RELATED,ESTABLISHED,DNAT"));
    }
}
