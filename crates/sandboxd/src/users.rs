//! Minimal `/etc/passwd` lookup (no NSS: the template only has local users).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
}

pub fn parse_passwd(text: &str, name: &str) -> Option<Account> {
    text.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 || f[0] != name {
            return None;
        }
        Some(Account {
            name: f[0].to_string(),
            uid: f[2].parse().ok()?,
            gid: f[3].parse().ok()?,
            home: f[5].to_string(),
            shell: if f[6].is_empty() { "/bin/sh".into() } else { f[6].to_string() },
        })
    })
}

pub fn lookup(name: &str) -> Option<Account> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    parse_passwd(&text, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let t = "root:x:0:0:root:/root:/bin/bash\nagent:x:1000:1000:Agent,,,:/home/agent:/bin/bash\nbad:line\n";
        let a = parse_passwd(t, "agent").unwrap();
        assert_eq!((a.uid, a.gid), (1000, 1000));
        assert_eq!(a.home, "/home/agent");
        assert_eq!(a.shell, "/bin/bash");
        assert!(parse_passwd(t, "nobody").is_none());
        assert!(parse_passwd(t, "bad").is_none());
    }
}
