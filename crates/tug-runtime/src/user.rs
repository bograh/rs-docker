//! Resolving an image `User` against the container's `/etc/passwd` and `/etc/group`.
//!
//! The runtime reads those files only after `pivot_root` (or after joining the container's
//! mount namespace for exec), so absolute symlinks in the image resolve inside the
//! container and can never point at the host's files. This module only parses text.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdEntry {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupEntry {
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
}

/// The identity a container process runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecUser {
    pub uid: u32,
    pub gid: u32,
    pub additional_gids: Vec<u32>,
    pub home: String,
}

/// A numeric id, rejecting `u32::MAX` (`(uid_t)-1`, which `setres*id` treats as "unchanged").
fn valid_id(s: &str) -> Option<u32> {
    s.parse().ok().filter(|&id| id != u32::MAX)
}

/// Parse `/etc/passwd`, skipping comments and malformed lines.
pub fn parse_passwd(text: &str) -> Vec<PasswdEntry> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let f: Vec<&str> = line.split(':').collect();
            if f.len() < 4 {
                return None;
            }
            Some(PasswdEntry {
                name: f[0].to_string(),
                uid: valid_id(f[2])?,
                gid: valid_id(f[3])?,
                home: f.get(5).copied().unwrap_or_default().to_string(),
            })
        })
        .collect()
}

/// Parse `/etc/group`, skipping comments and malformed lines.
pub fn parse_group(text: &str) -> Vec<GroupEntry> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let f: Vec<&str> = line.split(':').collect();
            if f.len() < 3 {
                return None;
            }
            let members = f
                .get(3)
                .map(|m| m.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect())
                .unwrap_or_default();
            Some(GroupEntry { name: f[0].to_string(), gid: valid_id(f[2])?, members })
        })
        .collect()
}

/// Resolve `spec` (`""`, `name`, `uid`, `name:group`, `uid:gid`, ...) the way runc does:
/// numeric IDs need no passwd entry (gid defaults to 0, or the entry's gid if one exists);
/// names must exist. Supplementary groups come from `/etc/group` membership, and only
/// when no group was given explicitly. `u32::MAX` is rejected as a uid or gid everywhere.
///
/// Callers must read `/etc/passwd` and `/etc/group` only after `pivot_root` (or after joining
/// the container's mount namespace), from regular files only, and with a size cap.
pub fn resolve_user(spec: &str, passwd: Option<&str>, group: Option<&str>) -> Result<ExecUser, String> {
    let users = passwd.map(parse_passwd).unwrap_or_default();
    let groups = group.map(parse_group).unwrap_or_default();
    let (user_part, group_part) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };

    let mut out = ExecUser { uid: 0, gid: 0, additional_gids: Vec::new(), home: "/".into() };
    let entry = if user_part.is_empty() {
        users.iter().find(|u| u.uid == 0)
    } else if let Ok(uid) = user_part.parse::<u32>() {
        if uid == u32::MAX {
            return Err(format!("invalid user id {user_part}"));
        }
        out.uid = uid;
        users.iter().find(|u| u.uid == uid)
    } else {
        let e = users
            .iter()
            .find(|u| u.name == user_part)
            .ok_or_else(|| format!("unable to find user {user_part}: no matching entries in passwd file"))?;
        Some(e)
    };
    if let Some(e) = entry {
        out.uid = e.uid;
        out.gid = e.gid;
        out.home = e.home.clone();
    }

    match group_part.filter(|g| !g.is_empty()) {
        Some(g) => {
            out.gid = match g.parse::<u32>() {
                Ok(u32::MAX) => return Err(format!("invalid group id {g}")),
                Ok(gid) => gid,
                Err(_) => groups
                    .iter()
                    .find(|x| x.name == g)
                    .map(|x| x.gid)
                    .ok_or_else(|| format!("unable to find group {g}: no matching entries in group file"))?,
            };
        }
        None => {
            if let Some(e) = entry {
                out.additional_gids =
                    groups.iter().filter(|g| g.gid != out.gid && g.members.contains(&e.name)).map(|g| g.gid).collect();
            }
        }
    }
    if out.home.is_empty() {
        out.home = "/".into();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "# comment\nroot:x:0:0:root:/root:/bin/sh\napp:x:1000:1000:App:/home/app:/bin/sh\n\
                          broken-line\nbad:x:notanumber:1:::\nnohome:x:1001:1001\n";
    const GROUP: &str = "root:x:0:\napp:x:1000:\nextra:x:2000:app,other\nwheel:x:10:app\nnogroup:x:65534:\n";

    fn resolve(spec: &str) -> Result<ExecUser, String> {
        resolve_user(spec, Some(PASSWD), Some(GROUP))
    }

    #[test]
    fn parses_files() {
        let users = parse_passwd(PASSWD);
        assert_eq!(users.len(), 3);
        assert_eq!(users[1], PasswdEntry { name: "app".into(), uid: 1000, gid: 1000, home: "/home/app".into() });
        let groups = parse_group(GROUP);
        assert_eq!(groups[2].members, vec!["app".to_string(), "other".to_string()]);
    }

    #[test]
    fn empty_user_is_root() {
        assert_eq!(resolve("").unwrap(), ExecUser { uid: 0, gid: 0, additional_gids: vec![], home: "/root".into() });
        assert_eq!(resolve_user("", None, None).unwrap().home, "/");
    }

    #[test]
    fn name_gets_passwd_ids_and_memberships() {
        let u = resolve("app").unwrap();
        assert_eq!((u.uid, u.gid, u.home.as_str()), (1000, 1000, "/home/app"));
        assert_eq!(u.additional_gids, vec![2000, 10]);
    }

    #[test]
    fn numeric_ids() {
        let u = resolve("1000").unwrap();
        assert_eq!((u.uid, u.gid), (1000, 1000));
        let u = resolve("4242").unwrap();
        assert_eq!((u.uid, u.gid, u.home.as_str()), (4242, 0, "/"));
        let u = resolve("4242:77").unwrap();
        assert_eq!((u.uid, u.gid), (4242, 77));
        assert!(u.additional_gids.is_empty());
    }

    #[test]
    fn explicit_group_skips_memberships() {
        let u = resolve("app:nogroup").unwrap();
        assert_eq!((u.uid, u.gid), (1000, 65534));
        assert!(u.additional_gids.is_empty());
    }

    #[test]
    fn missing_home_defaults_to_root_dir() {
        assert_eq!(resolve("nohome").unwrap().home, "/");
    }

    #[test]
    fn rejects_uid_t_minus_one() {
        assert!(resolve("4294967295").is_err());
        assert!(resolve("0:4294967295").is_err());
        assert!(resolve("4294967295:0").is_err());
        let passwd = "ghost:x:4294967295:0:::\nbadgid:x:5:4294967295:::\n";
        assert!(parse_passwd(passwd).is_empty());
        assert!(resolve_user("ghost", Some(passwd), None).is_err());
        assert!(parse_group("g:x:4294967295:\n").is_empty());
        assert!(resolve_user("0:g", None, Some("g:x:4294967295:")).is_err());
    }

    #[test]
    fn unknown_names_are_errors() {
        assert!(resolve("nobody-here").unwrap_err().contains("unable to find user nobody-here"));
        assert!(resolve("app:nosuch").unwrap_err().contains("unable to find group nosuch"));
        assert!(resolve_user("app", None, None).is_err());
    }
}
