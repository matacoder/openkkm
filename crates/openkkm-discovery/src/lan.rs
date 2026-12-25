#[cfg(windows)]
use std::process::Command;

/// Known Ethernet MAC OUI prefixes (uppercase `XX:XX:XX`) for POS acquiring terminals and KKT.
/// Includes PAX Computer Technology (`C8:40:52`, seen on PAX Q25 / S300 terminals).
pub const PAX_OUIS: &[&str] = &[
    "C8:40:52", // PAX Computer Technology (Shenzhen) — Q25 / S300 / D200
    "00:18:C8", // PAX Technology
    "00:26:B8", // PAX Technology
    "40:A3:6B", // PAX Technology
    "84:7E:40", // PAX Technology
    "D4:81:D7", // PAX / POS terminal
    "00:08:DC", // WIZnet (used in many POS & KKT Ethernet modules)
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanCandidate {
    pub ip: String,
    pub mac: String,
    pub is_known_pos_vendor: bool,
}

pub fn normalize_mac(raw: &str) -> Option<String> {
    let cleaned = raw.trim().replace('-', ":").to_ascii_uppercase();
    let parts: Vec<&str> = cleaned.split(':').collect();
    if parts.len() != 6
        || parts
            .iter()
            .any(|p| p.len() != 2 || !p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(parts.join(":"))
}

pub fn is_known_pos_oui(mac: &str) -> bool {
    if mac.len() < 8 {
        return false;
    }
    let prefix = &mac[..8];
    PAX_OUIS.contains(&prefix)
}

/// OUI модулей Ethernet, встречающихся в ККТ (на них допустим зонд АТОЛ 5.x по TCP).
pub const KKT_MODULE_OUIS: &[&str] = &["00:08:DC"];

/// Хост может быть сетевой ККТ (а не платёжным терминалом PAX): известный OUI Ethernet-модуля ККТ
/// или явно разрешённое зондирование неизвестного соседа.
pub fn may_be_network_kkt(host: &LanCandidate) -> bool {
    let prefix = host.mac.get(..8).unwrap_or("");
    !host.is_known_pos_vendor || KKT_MODULE_OUIS.contains(&prefix)
}

/// Отбор LAN-соседей для активного зондирования: по умолчанию только устройства с OUI известных
/// производителей терминалов/ККТ. Остальные (ПК, принтеры, роутеры, камеры) не трогаются, пока
/// зондирование неизвестных соседей не разрешено явно (`allow_unknown`).
pub fn select_lan_probe_targets(list: Vec<LanCandidate>, allow_unknown: bool) -> Vec<LanCandidate> {
    list.into_iter()
        .filter(|c| allow_unknown || c.is_known_pos_vendor)
        .collect()
}

/// Parse Windows `arp -a` output into `LanCandidate` entries.
pub fn parse_windows_arp(output: &str) -> Vec<LanCandidate> {
    let mut out = Vec::new();
    for line in output.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let ip = cols[0];
        if !is_unicast_ipv4(ip) {
            continue;
        }
        let Some(mac) = normalize_mac(cols[1]) else {
            continue;
        };
        if mac == "FF:FF:FF:FF:FF:FF" || mac == "00:00:00:00:00:00" {
            continue;
        }
        let is_known_pos_vendor = is_known_pos_oui(&mac);
        out.push(LanCandidate {
            ip: ip.to_string(),
            mac,
            is_known_pos_vendor,
        });
    }
    // Prioritize known PAX / POS vendors first
    out.sort_by_key(|c| (!c.is_known_pos_vendor, c.ip.clone()));
    out
}

/// Parse Linux `/proc/net/arp` table into `LanCandidate` entries.
pub fn parse_linux_proc_arp(content: &str) -> Vec<LanCandidate> {
    let mut out = Vec::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let ip = cols[0];
        if !is_unicast_ipv4(ip) {
            continue;
        }
        let Some(mac) = normalize_mac(cols[3]) else {
            continue;
        };
        if mac == "FF:FF:FF:FF:FF:FF" || mac == "00:00:00:00:00:00" {
            continue;
        }
        let is_known_pos_vendor = is_known_pos_oui(&mac);
        out.push(LanCandidate {
            ip: ip.to_string(),
            mac,
            is_known_pos_vendor,
        });
    }
    out.sort_by_key(|c| (!c.is_known_pos_vendor, c.ip.clone()));
    out
}

fn is_unicast_ipv4(s: &str) -> bool {
    let Ok(ip) = s.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let oct = ip.octets();
    !ip.is_loopback()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_unspecified()
        && oct[3] != 255
}

/// Enumerate LAN neighbors from the OS ARP cache.
/// To keep scanning ultra-fast and non-intrusive on busy networks, returns all known POS OUI hosts
/// plus up to 32 recent dynamic LAN hosts.
pub fn enumerate_lan_candidates() -> Vec<LanCandidate> {
    #[cfg(windows)]
    let mut list = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("arp")
            .arg("-a")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()
            .map(|o| parse_windows_arp(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    };

    #[cfg(not(windows))]
    let mut list = std::fs::read_to_string("/proc/net/arp")
        .map(|s| parse_linux_proc_arp(&s))
        .unwrap_or_default();

    list.truncate(32);
    list
}

/// Асинхронная версия [`enumerate_lan_candidates`]: запуск `arp -a` / чтение `/proc/net/arp`
/// выполняется в пуле блокирующих задач и не останавливает рабочие потоки tokio.
pub async fn enumerate_lan_candidates_async() -> Vec<LanCandidate> {
    tokio::task::spawn_blocking(enumerate_lan_candidates)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pax_q25_mac_in_windows_arp() {
        let sample = r#"
Interface: 192.168.1.10 --- 0x6
  Internet Address      Physical Address      Type
  192.168.1.1           aa-bb-cc-dd-ee-01     dynamic
  192.168.1.45          c8-40-52-e4-7e-c5     dynamic
  192.168.1.255         ff-ff-ff-ff-ff-ff     static
  224.0.0.22            01-00-5e-00-00-16     static
"#;
        let parsed = parse_windows_arp(sample);
        assert_eq!(parsed.len(), 2);
        // PAX Q25 (C8:40:52:E4:7E:C5) must be prioritized first!
        assert_eq!(parsed[0].ip, "192.168.1.45");
        assert_eq!(parsed[0].mac, "C8:40:52:E4:7E:C5");
        assert!(parsed[0].is_known_pos_vendor);
    }

    #[test]
    fn lan_probe_targets_only_known_oui_by_default() {
        let sample = r#"
  192.168.1.1           aa-bb-cc-dd-ee-01     dynamic
  192.168.1.20          10-20-30-40-50-60     dynamic
  192.168.1.45          c8-40-52-e4-7e-c5     dynamic
  192.168.1.50          00-08-dc-11-22-33     dynamic
"#;
        let parsed = parse_windows_arp(sample);
        assert_eq!(parsed.len(), 4);
        let targets = select_lan_probe_targets(parsed.clone(), false);
        let ips: Vec<&str> = targets.iter().map(|c| c.ip.as_str()).collect();
        assert_eq!(ips, vec!["192.168.1.45", "192.168.1.50"]);
        assert_eq!(select_lan_probe_targets(parsed, true).len(), 4);
    }

    #[test]
    fn network_kkt_probe_skips_pax_but_keeps_kkt_modules() {
        let pax = LanCandidate {
            ip: "192.168.1.45".into(),
            mac: "C8:40:52:E4:7E:C5".into(),
            is_known_pos_vendor: true,
        };
        let wiznet = LanCandidate {
            ip: "192.168.1.50".into(),
            mac: "00:08:DC:11:22:33".into(),
            is_known_pos_vendor: true,
        };
        assert!(!may_be_network_kkt(&pax));
        assert!(may_be_network_kkt(&wiznet));
    }

    #[tokio::test]
    async fn async_enumeration_does_not_fail() {
        // Блокирующий `arp -a` уходит в spawn_blocking; результат совпадает по форме с синхронным.
        let list = enumerate_lan_candidates_async().await;
        assert!(list.len() <= 32);
    }

    #[test]
    fn detects_pax_in_linux_proc_arp() {
        let sample = "IP address       HW type     Flags       HW address            Mask     Device\n\
                      192.168.1.77     0x1         0x2         c8:40:52:e4:7e:c5     *        eth0\n";
        let parsed = parse_linux_proc_arp(sample);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].is_known_pos_vendor);
    }
}
