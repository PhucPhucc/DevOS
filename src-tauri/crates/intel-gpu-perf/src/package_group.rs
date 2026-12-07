use std::io;

use super::linux_package::{GROUP, invalid, tool};

const GETENT: &str = "/usr/bin/getent";
const GROUPADD: &str = "/usr/sbin/groupadd";

pub(super) fn create() -> io::Result<u32> {
    if lookup(&["group", GROUP])?.is_some() || lookup(&["-s", "files", "group", GROUP])?.is_some() {
        return Err(invalid(
            "devos-gpu already exists without a companion ownership record",
        ));
    }
    if !tool(GROUPADD).args(["--system", GROUP]).status()?.success() {
        return Err(invalid(
            "could not create the reserved local devos-gpu group",
        ));
    }
    let local = lookup(&["-s", "files", "group", GROUP])?
        .ok_or_else(|| invalid("the new local group could not be read"))?;
    let (gid, _) = parse_group(&local)?;
    verify(gid, true)?;
    Ok(gid)
}

pub(super) fn verify(gid: u32, require_empty: bool) -> io::Result<()> {
    let local = lookup(&["-s", "files", "group", GROUP])?
        .ok_or_else(|| invalid("devos-gpu is missing from the local group database"))?;
    let recorded = gid.to_string();
    if lookup(&["group", GROUP])?.as_deref() != Some(local.as_str())
        || lookup(&["group", &recorded])?.as_deref() != Some(local.as_str())
    {
        return Err(invalid("devos-gpu resolves to a conflicting identity"));
    }
    let (actual_gid, members) = parse_group(&local)?;
    if actual_gid != gid {
        return Err(invalid(
            "devos-gpu has a different GID from the companion record",
        ));
    }
    let groups = lookup(&["-s", "files", "group"])?
        .ok_or_else(|| invalid("the local group database is unavailable"))?;
    if groups
        .lines()
        .filter(|line| line.split(':').nth(2) == Some(recorded.as_str()))
        .count()
        != 1
    {
        return Err(invalid(
            "the devos-gpu GID conflicts with another local group",
        ));
    }
    let users = lookup(&["-s", "files", "passwd"])?
        .ok_or_else(|| invalid("the local account database is unavailable"))?;
    if users.lines().any(|line| primary_gid(line) == Some(gid)) {
        return Err(invalid("devos-gpu must not be an account's primary group"));
    }
    let shadow = lookup(&["-s", "files", "gshadow", GROUP])?
        .ok_or_else(|| invalid("the local devos-gpu group policy is unavailable"))?;
    if !valid_shadow(&shadow, members) {
        return Err(invalid(
            "devos-gpu must have a locked password, no group administrators, and matching membership",
        ));
    }
    if require_empty && !members.is_empty() {
        return Err(invalid(
            "remove old devos-gpu memberships before reinstalling the companion",
        ));
    }
    Ok(())
}

fn parse_group(line: &str) -> io::Result<(u32, &str)> {
    let fields = line.split(':').collect::<Vec<_>>();
    match fields.as_slice() {
        [name, "x", gid, members] if *name == GROUP => {
            let gid = gid
                .parse::<u32>()
                .ok()
                .filter(|gid| *gid != 0)
                .ok_or_else(|| invalid("invalid devos-gpu GID"))?;
            Ok((gid, members))
        }
        _ => Err(invalid("unexpected local devos-gpu group record")),
    }
}

fn valid_shadow(line: &str, members: &str) -> bool {
    let fields = line.split(':').collect::<Vec<_>>();
    matches!(fields.as_slice(), [name, password, "", listed]
        if *name == GROUP && *listed == members && !password.is_empty()
            && password.bytes().all(|byte| matches!(byte, b'!' | b'*')))
}

fn primary_gid(passwd_line: &str) -> Option<u32> {
    passwd_line.split(':').nth(3)?.parse().ok()
}

fn lookup(args: &[&str]) -> io::Result<Option<String>> {
    let output = tool(GETENT).args(args).output()?;
    match output.status.code() {
        Some(0) => String::from_utf8(output.stdout)
            .map(|text| Some(text.trim_end_matches('\n').to_owned()))
            .map_err(|_| invalid("the account database returned invalid text")),
        Some(2)
            if args
                .last()
                .is_some_and(|key| !matches!(*key, "group" | "passwd")) =>
        {
            Ok(None)
        }
        _ => Err(invalid("could not query the system account database")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_group_records_do_not_allow_passwords_or_group_admins() {
        assert_eq!(
            parse_group("devos-gpu:x:744:alice").unwrap(),
            (744, "alice")
        );
        assert!(parse_group("devos-gpu:x:0:alice").is_err());
        assert!(parse_group("devos-gpu:x:744:alice\nother:x:745:").is_err());
        assert!(valid_shadow("devos-gpu:!::alice", "alice"));
        assert!(valid_shadow("devos-gpu:!!::", ""));
        assert!(!valid_shadow("devos-gpu:::alice", "alice"));
        assert!(!valid_shadow("devos-gpu:!::bob", "alice"));
        assert!(!valid_shadow("devos-gpu:!:alice:alice", "alice"));
        assert_eq!(
            primary_gid("alice:x:1000:744:Alice:/home/alice:/bin/sh"),
            Some(744)
        );
    }
}
