use std::{
    collections::HashSet,
    fs::{self, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
};

use gix::{
    bstr::{BStr, ByteSlice},
    status::{
        Item, UntrackedFiles, index_worktree, plumbing::index_as_worktree::EntryStatus,
        tree_index::TrackRenames,
    },
};

use super::{Status, Unavailable};

const MAX_HISTORY_COMMITS: usize = 8192;

pub(super) fn sample() -> Result<Status, Unavailable> {
    check_layout()?;
    let options = gix::open::Options::isolated()
        .bail_if_untrusted(true)
        // Configuration consumers such as the filter pipeline use this filter.
        .filter_config_section(|section| section.source == gix::config::Source::Api)
        .config_overrides(["gitoxide.objects.noReplace=true"]);
    let repo = gix::open_opts(".", options).map_err(git_error)?;
    let worktree = repo.workdir().ok_or(Unavailable::UnsupportedRepository)?;
    let opened = fs::metadata(worktree).map_err(io_error)?;
    let selected = fs::metadata(".").map_err(io_error)?;
    if (opened.dev(), opened.ino()) != (selected.dev(), selected.ino()) {
        return Err(Unavailable::UnsupportedRepository);
    }

    let head = repo.head().map_err(git_error)?;
    let index = repo.index_or_empty().map_err(git_error)?;
    let mut conflicts = HashSet::new();
    let mut intent_to_add = HashSet::new();
    let mut excluded = HashSet::new();
    for entry in index.entries() {
        let path = entry.path(&index);
        if entry.mode.is_submodule() {
            return Err(Unavailable::SubmodulesUnsupported);
        }
        if has_env_component(path) {
            excluded.insert(path);
            continue;
        }
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            conflicts.insert(path);
        }
        if entry
            .flags
            .contains(gix::index::entry::Flags::INTENT_TO_ADD)
        {
            intent_to_add.insert(path);
        }
    }

    // Gitoxide applies its pathspec before opening an indexed worktree entry.
    let patterns = excluded.iter().map(|path| {
        let mut pattern = b":(exclude,literal)".to_vec();
        pattern.extend_from_slice(path);
        gix::bstr::BString::from(pattern)
    });
    let iter = repo
        .status(gix::progress::Discard)
        .map_err(git_error)?
        .index(index.clone().into())
        .index_worktree_submodules(None)
        .tree_index_track_renames(TrackRenames::Disabled)
        .index_worktree_rewrites(None)
        .untracked_files(UntrackedFiles::Files)
        .into_iter(patterns)
        .map_err(git_error)?;

    let (mut staged, mut unstaged, mut untracked) = (0, 0, 0);
    for item in iter {
        let item = item.map_err(git_error)?;
        if conflicts.contains(item.location()) || excluded.contains(item.location()) {
            continue;
        }
        match &item {
            Item::TreeIndex(_) if !intent_to_add.contains(item.location()) => staged += 1,
            Item::IndexWorktree(index_worktree::Item::Modification {
                status: EntryStatus::Change(_) | EntryStatus::IntentToAdd,
                ..
            }) => unstaged += 1,
            Item::IndexWorktree(index_worktree::Item::DirectoryContents { entry, .. })
                if entry.status == gix::dir::entry::Status::Untracked =>
            {
                untracked += 1;
            }
            _ => {}
        }
    }

    let (ahead, behind) = divergence(&repo, &head).unzip();
    Ok(Status::Available {
        branch: head
            .referent_name()
            .map(|name| display_branch(name.shorten())),
        detached: head.is_detached(),
        unborn: head.is_unborn(),
        ahead,
        behind,
        staged,
        unstaged,
        untracked,
        conflicted: conflicts.len() as u64,
        excluded_paths: excluded.len() as u64,
    })
}

fn check_layout() -> Result<(), Unavailable> {
    match symlink_metadata(".git")? {
        Some(metadata) if metadata.is_dir() => {}
        Some(metadata) if metadata.is_file() => return Err(Unavailable::GitFile),
        Some(_) => return Err(Unavailable::UnsupportedRepository),
        None => return Err(Unavailable::NotRepository),
    }
    for path in [
        ".git/objects",
        ".git/objects/info",
        ".git/objects/pack",
        ".git/refs",
        ".git/info",
    ] {
        if symlink_metadata(path)?.is_some_and(|metadata| !metadata.is_dir()) {
            return Err(Unavailable::UnsupportedRepository);
        }
    }
    for path in [".git/commondir", ".git/gitdir"] {
        if symlink_metadata(path)?.is_some() {
            return Err(Unavailable::UnsupportedRepository);
        }
    }
    for path in [
        ".git/objects/info/alternates",
        ".git/objects/info/http-alternates",
    ] {
        if symlink_metadata(path)?.is_some() {
            return Err(Unavailable::ExternalObjectStore);
        }
    }
    for path in [
        ".git/HEAD",
        ".git/index",
        ".git/config",
        ".git/config.worktree",
        ".git/packed-refs",
        ".git/shallow",
    ] {
        if symlink_metadata(path)?.is_some_and(|metadata| !metadata.is_file()) {
            return Err(Unavailable::UnsupportedRepository);
        }
    }
    Ok(())
}

fn symlink_metadata(path: impl AsRef<Path>) -> Result<Option<Metadata>, Unavailable> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

fn has_env_component(path: &BStr) -> bool {
    path.split(|byte| *byte == b'/')
        .any(|name| name == b".env" || name.starts_with(b".env."))
}

fn divergence(repo: &gix::Repository, head: &gix::Head<'_>) -> Option<(u64, u64)> {
    if repo.is_shallow() {
        return None;
    }
    let local = head.id()?.detach();
    let upstream = tracking_ref(repo, head.referent_name()?)?;
    let remote = repo
        .find_reference(upstream.as_ref())
        .ok()?
        .peel_to_id()
        .ok()?
        .detach();
    if local == remote {
        return Some((0, 0));
    }
    let local = ancestors(repo, local)?;
    let remote = ancestors(repo, remote)?;
    Some((
        local.difference(&remote).count() as u64,
        remote.difference(&local).count() as u64,
    ))
}

fn ancestors(repo: &gix::Repository, tip: gix::ObjectId) -> Option<HashSet<gix::ObjectId>> {
    let mut ids = HashSet::new();
    for commit in repo.rev_walk([tip]).all().ok()? {
        if ids.len() == MAX_HISTORY_COMMITS {
            return None;
        }
        ids.insert(commit.ok()?.id);
    }
    Some(ids)
}

fn tracking_ref(
    repo: &gix::Repository,
    branch: &gix::refs::FullNameRef,
) -> Option<gix::refs::FullName> {
    // Read only these data keys. Keep local sections excluded from Gitoxide's
    // config consumers, and never construct a remote or access its URL.
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    let branch = Some(branch.shorten());
    let remote = config.string_by("branch", branch, "remote")?;
    let merge_refs = config.strings_by("branch", branch, "merge")?;
    let [merge] = merge_refs.as_slice() else {
        return None;
    };
    let merge = gix::refs::FullName::try_from(merge.clone()).ok()?;
    if remote.as_bstr() == "." {
        return Some(merge);
    }

    let fetch = config.strings_by("remote", Some(remote.as_bstr()), "fetch")?;
    let specs = fetch
        .iter()
        .map(|value| gix::refspec::parse(value.as_bstr(), gix::refspec::parse::Operation::Fetch))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let null_id = repo.object_hash().null();
    let group = gix::refspec::MatchGroup { specs };
    let matches = group.match_lhs(std::iter::once(gix::refspec::match_group::Item {
        full_ref_name: merge.as_bstr(),
        target: &null_id,
        object: None,
    }));
    let mut destinations = matches
        .mappings
        .into_iter()
        .filter_map(|mapping| mapping.rhs);
    let tracking = destinations.next()?;
    if destinations.any(|destination| destination != tracking) {
        return None;
    }
    gix::refs::FullName::try_from(tracking.into_owned()).ok()
}

fn display_branch(branch: &BStr) -> String {
    let mut display = String::new();
    for character in branch.chars() {
        let escaped = match character {
            '\\' => "\\\\".to_owned(),
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => character.escape_unicode().to_string(),
            _ if character.is_control() => character.escape_unicode().to_string(),
            _ => character.to_string(),
        };
        if display.len() + escaped.len() > 256 {
            display.push('…');
            break;
        }
        display.push_str(&escaped);
    }
    display
}

fn io_error(error: io::Error) -> Unavailable {
    if error.kind() == io::ErrorKind::PermissionDenied {
        Unavailable::AccessDenied
    } else {
        Unavailable::ReadFailed
    }
}

fn git_error(error: gix::Error) -> Unavailable {
    if error.iter_errors().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
    }) {
        Unavailable::AccessDenied
    } else {
        Unavailable::ReadFailed
    }
}
