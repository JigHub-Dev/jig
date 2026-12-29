//! `jig git pull`: the commits a remote has beyond what jig knows enter as one `land` each.
//!
//! The client fetched them (with the person's `git` and credentials) into a repository on this disk;
//! the server only reads it. Nothing is recorded per remote: the point to continue from is derived
//! from the trunk itself, so it survives a lost cache and a second machine. A commit of the remote's
//! first-parent line is *known* when
//!
//! * the server's mirror of the trunk has that very SHA (what `jig git mirror run` pushed),
//! * a change keeps it as its Git origin (`jig git import`, `git push jig::`, an earlier pull), or
//! * its `Jig-Manifest` trailer names a change whose mirror tree is the commit's tree (a mirrored
//!   commit whose SHA was rewritten on the way).
//!
//! The newest known commit is the base. Only what follows it enters, and only if the trunk's Git view
//! has not changed since the change that commit is: otherwise both sides have work of their own and
//! the pull stops without touching the trunk.

// lang:file
use jig_types::tr;
use std::collections::HashMap;

use super::*;

/// How many commits or changes of each side an error message lists.
const LISTED: usize = 10;

/// One commit of the remote's first-parent line.
struct Link {
    sha: String,
    tree: String,
    parents: usize,
    author: String,
    message: String,
}

impl Link {
    fn subject(&self) -> String {
        limits::cut(self.message.lines().next().unwrap_or("").trim(), 100).to_string()
    }

    fn summary(&self) -> Value {
        json!({
            "commit": self.sha,
            "author": limits::cut(&self.author, limits::PERSON_MAX),
            "subject": self.subject(),
            "merge": self.parents > 1,
        })
    }
}

fn short(sha: &str) -> &str {
    &sha[..12.min(sha.len())]
}

/// The first-parent line of `tip`, newest first.
fn first_parent_line(mut cmd: std::process::Command, tip: &str) -> Result<Vec<Link>> {
    cmd.args([
        "log",
        "--first-parent",
        "--no-mailmap",
        "-z",
        "--format=%x01%H%x1f%T%x1f%P%x1f%an <%ae>%x1f%B",
        tip,
        "--",
    ]);
    let out = cmd.output().map_err(|e| git_err("log", &e.to_string()))?;
    if !out.status.success() {
        return Err(jig_git::on_command(
            git_err("log", &String::from_utf8_lossy(&out.stderr)),
            &cmd,
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter_map(|token| {
            let mut fields = token
                .trim_start_matches('\n')
                .strip_prefix('\u{1}')?
                .splitn(5, '\u{1f}');
            Some(Link {
                sha: fields.next()?.to_string(),
                tree: fields.next()?.to_string(),
                parents: fields.next()?.split_whitespace().count(),
                author: fields.next()?.to_string(),
                message: fields.next()?.to_string(),
            })
        })
        .collect())
}

impl Project {
    /// `git_push(project, gitdir, sha, pull: true, dry_run)`: see the module docs.
    pub fn git_pull(&self, gitdir: &str, sha: &str, dry_run: bool) -> Result<Value> {
        let repo = Path::new(gitdir);
        if !repo.is_absolute() {
            return Err(JigError::invalid(
                tr!(es: "gitdir debe ser una ruta absoluta", en: "gitdir must be an absolute path"),
            ));
        }
        let sha = {
            let mut cmd = git(Some(repo));
            cmd.args(["rev-parse", "-q", "--verify", &format!("{sha}^{{commit}}")]);
            run_git(cmd, "rev-parse")?.trim().to_string()
        };
        // Commits and trees are compared with those of a mirror of the same format.
        let format = ObjectFormat::of_id(&sha);
        let (mirror, _, tip) = self.mirror_sync_as(format)?;

        // The mirror is linear: line `i` from its head is `@(tip - i)`.
        let mut log = git(Some(&mirror));
        log.args([
            "log",
            "--first-parent",
            "--format=%H %T",
            "refs/heads/main",
            "--",
        ]);
        let mut mirrored: HashMap<String, u64> = HashMap::new();
        let mut trees: HashMap<u64, String> = HashMap::new();
        for (i, line) in run_git(log, "log")?.lines().enumerate() {
            let Some((commit, tree)) = line.split_once(' ') else {
                continue;
            };
            let tx = tip.saturating_sub(i as u64);
            mirrored.insert(commit.to_string(), tx);
            trees.insert(tx, tree.to_string());
        }
        let records = self.store.records(1..=tip)?;
        let mut origins: HashMap<String, u64> = HashMap::new();
        let mut manifests: HashMap<String, u64> = HashMap::new();
        for r in &records {
            let origin = r.dossier.git.as_ref().map(|g| g.commit.as_str());
            if let Some(commit) = origin.or(r.dossier.snapshot_of.as_deref()) {
                origins.insert(commit.to_string(), r.id.0);
            }
            manifests.insert(r.manifest.to_hex(), r.id.0);
        }
        let known = |link: &Link| -> Option<u64> {
            mirrored
                .get(&link.sha)
                .copied()
                .or_else(|| origins.get(link.sha.as_str()).copied())
                .or_else(|| {
                    let tx = *manifests.get(&parse_message(&link.message).manifest?)?;
                    (trees.get(&tx) == Some(&link.tree)).then_some(tx)
                })
        };

        let mut line = first_parent_line(git(Some(repo)), &sha)?;
        let found = line
            .iter()
            .enumerate()
            .find_map(|(i, link)| known(link).map(|tx| (i, tx)));
        let Some((at, base_tx)) = found else {
            return Err(refused(
                "unrelated",
                &tr!(es: "el remoto y el tronco no tienen ninguna confirmación en común", en: "the remote and the trunk have no commit in common"),
                &records,
                &line,
            ));
        };
        let base = line[at].sha.clone();
        line.truncate(at);
        line.reverse();
        if line.is_empty() {
            return Ok(json!({
                "pull": true, "dry_run": dry_run, "commits": 0, "tx": tip, "entered": [],
                "base": {"commit": base, "tx": base_tx}, "ahead": tip - base_tx,
            }));
        }
        if trees.get(&base_tx) != trees.get(&tip) {
            let since: Vec<TxRecord> = records.into_iter().filter(|r| r.id.0 > base_tx).collect();
            line.reverse();
            return Err(refused(
                "diverged",
                &tr!(es: "las historias divergieron desde {} (@{base_tx})", en: "the histories diverged from {} (@{base_tx})", short(&base)),
                &since,
                &line,
            ));
        }
        let merges = line.iter().filter(|l| l.parents > 1).count();
        if dry_run {
            return Ok(json!({
                "pull": true, "dry_run": true, "commits": line.len(), "tx": tip, "entered": [],
                "base": {"commit": base, "tx": base_tx}, "merges": merges,
                "would_enter": line.iter().map(Link::summary).collect::<Vec<_>>(),
            }));
        }
        let commits = headers_in(git(Some(repo)), &format!("{base}..{sha}"), true)?;
        let task = format!("pull desde git ({} → {})", short(&base), short(&sha));
        let entered = self.replay_in_scratch(&task, repo, &base, tip, &commits, &git, u64::MAX)?;
        let (_, head, tip) = self.mirror_sync_as(format)?;
        let mut response = json!({
            "pull": true,
            "dry_run": false,
            "commits": entered.len(),
            "tx": tip,
            "head": head,
            "same_head": head == sha,
            "base": {"commit": base, "tx": base_tx},
            "merges": merges,
        });
        crate::batch::carry_check(&mut response, &entered);
        response["entered"] = Value::Array(entered);
        Ok(response)
    }
}

/// How many of the changes only jig has a comparison names.
const ONLY_LISTED: usize = 100;

impl Project {
    /// `git_mirror(known_of: shas)`: which of the commits of a repository the trunk knows (the
    /// newest one, by the mirror or by the Git origin a change keeps) and what entered after it.
    /// Nothing enters.
    pub(crate) fn git_common(&self, shas: &[&str]) -> Result<Value> {
        let format = (shas.iter())
            .map(|sha| ObjectFormat::of_id(sha))
            .find(|format| *format == ObjectFormat::Sha256)
            .unwrap_or_default();
        let (mirror, _, tip) = self.mirror_sync_as(format)?;
        let mut log = git(Some(&mirror));
        log.args(["rev-list", "--first-parent", "refs/heads/main", "--"]);
        // The mirror is linear: line `i` from its head is `@(tip - i)`.
        let mirrored: HashMap<String, u64> = (run_git(log, "rev-list")?.lines().enumerate())
            .map(|(i, sha)| (sha.to_string(), tip.saturating_sub(i as u64)))
            .collect();
        let records = (1..=tip)
            .map(|n| {
                jig_git::check_stop()?;
                self.store.record(TxId(n))
            })
            .collect::<Result<Vec<_>>>()?;
        let origins: HashMap<&str, u64> = (records.iter())
            .filter_map(|r| {
                let origin = r.dossier.git.as_ref().map(|g| g.commit.as_str());
                Some((origin.or(r.dossier.snapshot_of.as_deref())?, r.id.0))
            })
            .collect();
        let base = (shas.iter())
            .filter_map(|&sha| {
                let tx = mirrored.get(sha).or_else(|| origins.get(sha))?;
                Some((*tx, sha))
            })
            .max_by_key(|&(tx, _)| tx);
        // A project created empty takes a whole history.
        let pristine = tip == 1 && self.tip_state()?.1.is_empty() && origins.is_empty();
        let after = match base {
            Some((tx, _)) => tx,
            None if pristine => tip,
            None => 0,
        };
        let only: Vec<Value> = (records.iter())
            .filter(|r| r.id.0 > after)
            .map(|r| json!({"tx": r.id.0, "motive": r.motive}))
            .collect();
        Ok(json!({
            "tx": tip,
            "pristine": pristine,
            "base": base.map(|(tx, commit)| json!({"commit": commit, "tx": tx})),
            "jig_only": {"count": only.len(), "changes": only[..only.len().min(ONLY_LISTED)]},
        }))
    }
}

/// A pull that does not enter: what each side has, newest first.
fn refused(reason: &str, why: &str, jig: &[TxRecord], remote: &[Link]) -> JigError {
    let mut message = tr!(es: "{why}: no se ha cambiado nada en el tronco.\nSolo en jig:", en: "{why}: nothing was changed on the trunk.\nOnly in jig:");
    for r in jig.iter().rev().take(LISTED) {
        let motive = r.motive.lines().next().unwrap_or("");
        message.push_str(&format!("\n  @{} {}", r.id.0, limits::cut(motive, 100)));
    }
    message.push_str(&tr!(es: "\nSolo en el remoto:", en: "\nOnly on the remote:"));
    for l in remote.iter().take(LISTED) {
        message.push_str(&format!("\n  {} {}", short(&l.sha), l.subject()));
    }
    message.push_str(&tr!(es: "\n(jig: {} en total; remoto: {} en total). Lleva los cambios de jig al remoto y combínalos allí (git merge en un clon tuyo de jig::<proyecto> y del remoto), o entra los del remoto a mano; jig nunca fuerza ni sobrescribe.", en: "\n(jig: {} in total; remote: {} in total). Take the jig changes to the remote and combine them there (git merge in a clone of yours of jig::<project> and of the remote), or land the remote ones by hand; jig never forces or overwrites.", jig.len(),
        remote.len()));
    JigError::new(ErrorCode::Conflict, message).with_details(json!({
        "reason": reason,
        "jig": jig.iter().rev().take(LISTED).map(|r| json!({"tx": r.id.0, "motive": r.motive})).collect::<Vec<_>>(),
        "remote": remote.iter().take(LISTED).map(Link::summary).collect::<Vec<_>>(),
    }))
}
