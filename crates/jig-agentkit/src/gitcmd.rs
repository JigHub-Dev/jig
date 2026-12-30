//! Recognizes `git` in a command line, to tell the agent the jig equivalent (contract F6 §1.3).
//! jig never runs Git; this only reads text.

use crate::shell::{Simple, simple_commands, strip_prefix};

/// A `git` invocation found in a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitUse {
    /// The subcommand (`commit`, `status`, ...); empty for a bare `git`.
    pub sub: String,
    /// The words after the subcommand.
    pub args: Vec<String>,
    /// Where it runs, when the line says (`-C dir`, or the last `cd dir` before it); `None` = the caller's directory.
    pub dir: Option<String>,
    /// Whether `--git-dir` or `--work-tree` pointed it somewhere explicit.
    pub explicit_repo: bool,
}

/// What to do about one invocation inside a jig folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Harmless without a repository (`--version`, `diff --no-index`, `help`).
    Allow,
    /// Not available: the text says what to do in jig.
    Deny(String),
}

/// Every `git` invocation `line` runs.
pub fn git_uses(line: &str) -> Vec<GitUse> {
    simple_commands(line)
        .iter()
        .filter_map(from_simple)
        .collect()
}

pub(crate) fn from_simple(cmd: &Simple) -> Option<GitUse> {
    let words = strip_prefix(&cmd.words);
    let first = words.first()?;
    if first.rsplit('/').next() != Some("git") {
        return None;
    }
    let mut dir: Option<String> = cmd.cds.last().cloned();
    let mut explicit_repo = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i].as_str();
        match w {
            "-C" => {
                if let Some(d) = words.get(i + 1) {
                    dir = Some(match &dir {
                        Some(base) if !d.starts_with('/') => format!("{base}/{d}"),
                        _ => d.clone(),
                    });
                }
                i += 2;
            }
            "-c" | "--config-env" | "--namespace" | "--super-prefix" | "--exec-path" => i += 2,
            "--git-dir" | "--work-tree" => {
                explicit_repo = true;
                i += 2;
            }
            _ if w.starts_with("--git-dir=") || w.starts_with("--work-tree=") => {
                explicit_repo = true;
                i += 1;
            }
            _ if w.starts_with('-') => i += 1,
            _ => break,
        }
    }
    let sub = words.get(i).cloned().unwrap_or_default();
    let args = words
        .get(i + 1..)
        .map(<[String]>::to_vec)
        .unwrap_or_default();
    Some(GitUse {
        sub,
        args,
        dir,
        explicit_repo,
    })
}

fn has(args: &[String], names: &[&str]) -> bool {
    args.iter().any(|a| names.contains(&a.as_str()))
}

/// The verdict on `g` when it runs inside a jig folder (where there is no Git repository). With
/// `can_land` false no reason asks for a `land`: the caller says how the work ends instead.
pub fn verdict(g: &GitUse, can_land: bool) -> Verdict {
    let deny = |text: &str| Verdict::Deny(text.to_string());
    let ending = |with: &str, without: &str| deny(if can_land { with } else { without });
    let a = &g.args;
    match g.sub.as_str() {
        "" | "version" | "help" | "--version" => Verdict::Allow,
        "diff" if has(a, &["--no-index"]) => Verdict::Allow,
        "restore" => deny(
            "En jig: jig discard <ruta> (o --all) devuelve archivos a tu base y guarda antes una foto; jig cat --base <ruta> enseña cómo estaban.",
        ),
        "commit" | "add" | "rm" | "mv" | "am" | "apply" | "update-index" => ending(
            "Aquí no hay Git ni hace falta guardar: edita y entra con jig land \"por qué\" (jig status dice qué llevas).",
            "Aquí no hay Git ni hace falta guardar: edita y ya está (jig status dice qué llevas).",
        ),
        "push" | "pull" | "fetch" | "remote" | "clone" | "submodule" => ending(
            "Aquí no hay remotos: el tronco lo mantiene jigd. jig sync pone tu carpeta al día; jig land \"por qué\" entra tu cambio.",
            "Aquí no hay remotos: el tronco lo mantiene jigd. jig sync pone tu carpeta al día.",
        ),
        "merge" | "rebase" | "cherry-pick" | "revert" => deny(
            "jig une solo al entrar: jig sync trae el tronco y, si hay choque, marca los tramos que chocan: edítalos y jig resolve <ruta> (--theirs o --mine solo como último recurso). Para deshacer un cambio ya entrado, el servidor revierte lo que rompe las pruebas; jig reapply @N lo recupera.",
        ),
        "checkout" | "switch" | "branch" | "worktree" | "stash" | "reset" | "clean" | "tag" => {
            deny(
                "Aquí no hay ramas ni stash: jig start \"tarea\" te da una carpeta propia; jig discard --all (o <ruta>) devuelve archivos a tu base; jig photos y jig undo <foto> vuelven a un estado anterior de tu carpeta.",
            )
        }
        "init" => deny(
            "No hagas git init: la carpeta ya es de jig (jig start \"tarea\" te da otra si necesitas una).",
        ),
        "status" => deny("En jig: jig status (borrador, conflictos, distancia al tronco)."),
        "log" | "shortlog" | "reflog" | "describe" => deny(
            "En jig: jig log [ruta] [--agent a] [--since 2h] lista los cambios; jig show @N abre uno.",
        ),
        "show" | "cat-file" => deny(
            "En jig: jig show @N (ficha del cambio) o jig cat @N <ruta> (contenido en ese cambio).",
        ),
        "diff" | "difftool" => deny(
            "En jig: jig status lista tu borrador; jig diff el diff de tu borrador; jig diff @N [ruta] (o jig show @N --diff) el de un cambio; jig diff @A..@B el neto entre dos estados del tronco; jig cat @N <ruta> el contenido. Para comparar dos archivos: git diff --no-index a b sí está permitido.",
        ),
        "blame" | "annotate" | "bisect" => {
            deny("En jig: jig why <ruta>:<línea> dice qué cambio introdujo esa línea y por qué.")
        }
        "ls-files" | "grep" | "ls-tree" | "rev-parse" | "config" | "gc" | "prune"
        | "filter-branch" | "update-ref" | "format-patch" => deny(
            "Aquí no hay repositorio Git. Busca con rg/fd; jig status, jig log y jig why <ruta> dan el estado y la historia.",
        ),
        other => ending(
            &format!(
                "git {other}: aquí no hay repositorio Git. jig help lista lo que hay (jig start, jig status, jig land \"por qué\")."
            ),
            &format!(
                "git {other}: aquí no hay repositorio Git. jig help lista lo que hay (jig start, jig status)."
            ),
        ),
    }
}

/// The patterns of `[agent_kit] block_test_commands` that `line` matches, in the order given.
///
/// A pattern is a command prefix: `make test` matches `make test` and `make test ARGS=x`, not `make test-unit`
/// (words are compared whole). `*` stands for any one word. A last word `$` means "and nothing else".
pub fn matched_test_patterns<'a>(line: &str, patterns: &'a [String]) -> Vec<&'a str> {
    let commands = simple_commands(line);
    let mut hit = Vec::new();
    for p in patterns {
        let want: Vec<&str> = p.split_whitespace().collect();
        if want.is_empty() {
            continue;
        }
        let exact = want.last() == Some(&"$");
        let want = if exact {
            &want[..want.len() - 1]
        } else {
            &want[..]
        };
        let matches = commands.iter().any(|c| {
            let words = strip_prefix(&c.words);
            let head: Vec<&str> = words
                .first()
                .map(|w| w.rsplit('/').next().unwrap_or(w))
                .into_iter()
                .chain(words.iter().skip(1).map(String::as_str))
                .collect();
            head.len() >= want.len()
                && (!exact || head.len() == want.len())
                && want.iter().zip(&head).all(|(w, h)| *w == "*" || w == h)
        });
        if matches {
            hit.push(p.as_str());
        }
    }
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subs(line: &str) -> Vec<String> {
        git_uses(line).into_iter().map(|g| g.sub).collect()
    }

    #[test]
    fn finds_git_where_it_runs() {
        for (line, want) in [
            ("git commit -m x", vec!["commit"]),
            ("git push", vec!["push"]),
            ("FOO=1 BAR=2 git commit", vec!["commit"]),
            ("command git push", vec!["push"]),
            ("/usr/bin/git push origin main", vec!["push"]),
            ("\\git add .", vec!["add"]),
            ("\"git\" add .", vec!["add"]),
            ("g''it add .", vec!["add"]),
            ("sudo git reset --hard", vec!["reset"]),
            ("env -i A=b git rebase main", vec!["rebase"]),
            ("env -u X git stash", vec!["stash"]),
            ("time git pull", vec!["pull"]),
            ("nice -n 5 git merge x", vec!["merge"]),
            ("ls | xargs git add", vec!["add"]),
            ("ls | xargs -n1 git add", vec!["add"]),
            ("echo hi; git push", vec!["push"]),
            ("make && git commit -am x", vec!["commit"]),
            ("make || git checkout -- .", vec!["checkout"]),
            ("true & git add .", vec!["add"]),
            ("(git commit)", vec!["commit"]),
            ("{ git commit; }", vec!["commit"]),
            ("if true; then git commit; fi", vec!["commit"]),
            ("echo \"$(git commit -m x)\"", vec!["commit"]),
            ("echo $(git add .)", vec!["add"]),
            ("echo `git add .`", vec!["add"]),
            ("bash -c 'git commit -m \"x\"'", vec!["commit"]),
            ("sh -lc \"git push\"", vec!["push"]),
            ("eval git add .", vec!["add"]),
            ("git -C sub add .", vec!["add"]),
            ("git -c user.name=x commit", vec!["commit"]),
            ("git --no-pager log", vec!["log"]),
            ("git --git-dir=/x/.git status", vec!["status"]),
            ("git\\\n commit", vec!["commit"]),
            ("cat <<EOF\ntext\nEOF\ngit add .", vec!["add"]),
            ("git status && git commit", vec!["status", "commit"]),
        ] {
            assert_eq!(subs(line), want, "{line}");
        }
    }

    #[test]
    fn ignores_git_that_is_only_text() {
        for line in [
            "echo git commit",
            "echo \"git commit\"",
            "echo 'git push'; ls",
            "rg \"git push\" docs",
            "rg 'git commit' .",
            "grep -rn 'git add' .",
            "cat <<EOF\ngit commit -m x\ngit push\nEOF",
            "cat <<'EOF'\ngit commit\nEOF\nls",
            "cat <<-EOF\n\tgit add .\n\tEOF\nls",
            "jig land \"no usar git commit\"",
            "printf 'git reset' > nota.txt",
            "# git commit",
            "ls # git push",
            "legit commit",
            "gitk --all",
            "git-lfs pull",
            "mygit add .",
            "cargo test git_commit",
            "echo hola > git.txt",
            "ls ~/git/commit",
            "",
            "   ",
        ] {
            assert!(git_uses(line).is_empty(), "{line}: {:?}", git_uses(line));
        }
    }

    #[test]
    fn heredoc_body_ends_at_its_delimiter_and_the_rest_counts() {
        let uses = git_uses("cat <<EOF > a.txt\ngit commit\nEOF\ngit add a.txt");
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].sub, "add");
    }

    #[test]
    fn directory_comes_from_dash_c_or_cd() {
        let g = &git_uses("git -C /elsewhere commit")[0];
        assert_eq!(g.dir.as_deref(), Some("/elsewhere"));
        let g = &git_uses("cd /other && git commit")[0];
        assert_eq!(g.dir.as_deref(), Some("/other"));
        let g = &git_uses("cd /other && git -C sub add .")[0];
        assert_eq!(g.dir.as_deref(), Some("/other/sub"));
        let g = &git_uses("git commit")[0];
        assert_eq!(g.dir, None);
        assert!(git_uses("git --work-tree=/x add .")[0].explicit_repo);
    }

    #[test]
    fn write_and_history_operations_are_denied_with_the_jig_equivalent() {
        for sub in [
            "commit",
            "push",
            "pull",
            "merge",
            "rebase",
            "checkout",
            "switch",
            "branch",
            "stash",
            "reset",
            "add",
            "worktree",
            "init",
            "clone",
            "fetch",
            "tag",
            "restore",
            "rm",
            "revert",
            "cherry-pick",
            "clean",
        ] {
            let g = GitUse {
                sub: sub.into(),
                args: vec![],
                dir: None,
                explicit_repo: false,
            };
            assert!(
                matches!(verdict(&g, true), Verdict::Deny(t) if t.contains("jig")),
                "{sub}"
            );
            assert!(
                matches!(verdict(&g, false), Verdict::Deny(t) if !t.contains("jig land")),
                "{sub}"
            );
        }
        let status = verdict(&git_uses("git status")[0], true);
        assert!(matches!(&status, Verdict::Deny(t) if t.contains("jig status")));
        let log = verdict(&git_uses("git log --oneline")[0], true);
        assert!(matches!(&log, Verdict::Deny(t) if t.contains("jig log")));
        let blame = verdict(&git_uses("git blame a.rs")[0], true);
        assert!(matches!(&blame, Verdict::Deny(t) if t.contains("jig why")));
    }

    #[test]
    fn harmless_uses_stay_allowed() {
        for line in [
            "git --version",
            "git",
            "git help commit",
            "git diff --no-index a b",
            "git version",
        ] {
            assert_eq!(verdict(&git_uses(line)[0], true), Verdict::Allow, "{line}");
        }
    }

    fn pats(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn full_batteries_are_matched_and_concrete_tests_are_not() {
        let p = pats(&[
            "make test",
            "go test ./...",
            "cargo test --workspace",
            "npx playwright test",
            "pytest $",
        ]);
        for line in [
            "make test",
            "make test ARGS=x",
            "cd web && make test",
            "go test ./... -race",
            "cargo test --workspace -j 4",
            "heavy cargo test --workspace",
            "pytest",
            "npx playwright test",
            "FOO=1 make test",
        ] {
            let hit = matched_test_patterns(line, &p);
            if line.starts_with("heavy") {
                // `heavy` is a wrapper of this project, not one jig knows: say so with a pattern for it.
                assert!(hit.is_empty(), "{line}");
            } else {
                assert!(!hit.is_empty(), "{line}");
            }
        }
        for line in [
            "make test-unit",
            "go test ./pkg/money",
            "go test -run TestX ./pkg/money",
            "cargo test -p jig-core",
            "cargo test --workspace-x",
            "pytest tests/test_x.py",
            "echo make test",
            "rg 'make test' docs",
            "npx playwright show-report",
        ] {
            assert!(matched_test_patterns(line, &p).is_empty(), "{line}");
        }
        assert_eq!(
            matched_test_patterns(
                "heavy cargo test --workspace",
                &pats(&["heavy cargo test --workspace"])
            )
            .len(),
            1
        );
        assert_eq!(
            matched_test_patterns("make test", &pats(&["make *"])).len(),
            1
        );
    }
}
