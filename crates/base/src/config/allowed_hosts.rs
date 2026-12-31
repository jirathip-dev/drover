use anyhow::{anyhow, Result};

pub(super) fn validate(hosts: &[String]) -> Result<()> {
    match hosts.iter().find(|entry| !is_host(entry)) {
        Some(entry) => Err(anyhow!(
            "allowed_hosts: `{entry}` is not a host name such as `drover.example.com` or `drover.example.com:8443`"
        )),
        None => Ok(()),
    }
}

fn is_host(entry: &str) -> bool {
    let (name, port) = entry.split_once(':').unwrap_or((entry, "443"));
    let known = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
    !name.is_empty() && name.chars().all(known) && port.parse::<u16>().is_ok_and(|p| p > 0)
}

#[cfg(test)]
mod tests {
    use crate::config::Config;
    use anyhow::Result;

    #[test]
    fn allowed_hosts_takes_plain_host_names_with_or_without_a_port() -> Result<()> {
        let read = |list: &str| toml::from_str::<Config>(&format!("allowed_hosts = [{list}]"))?.checked();
        assert_eq!(Config::default().allowed_hosts, Vec::<String>::new());
        let cfg = read("\"drover.example.com\", \"my-mac:8443\"")?;
        assert_eq!(cfg.allowed_hosts, ["drover.example.com", "my-mac:8443"]);
        for bad in [
            "",
            "*",
            "*.example.com",
            "https://a.example.com",
            "a.example.com/",
            "a b",
            "a:",
            "a:0",
            "a:b",
        ] {
            let said = read(&format!("\"{bad}\"")).err().map(|e| e.to_string());
            assert!(said.is_some_and(|e| e.contains("allowed_hosts")), "{bad}");
        }
        Ok(())
    }
}
