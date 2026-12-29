//! The pure parts of the bridge: commit messages with and without mirror trailers, identities.

use super::*;

#[test]
fn a_plain_message_is_the_motive() {
    let p = parse_message("arregla el bug\n\nCon detalle.\n\nSigned-off-by: Ana <a@b.c>\n");
    assert_eq!(
        p.motive,
        "arregla el bug\n\nCon detalle.\n\nSigned-off-by: Ana <a@b.c>"
    );
    assert_eq!(p.agent, None);
    assert_eq!(parse_message("").motive, "");
}

#[test]
fn mirror_trailers_give_back_agent_model_task_person_and_reversion() {
    let message = "revierte @2\n\nJig-Tx: @5\nJig-Task: tarea con salto\nJig-Agent: agente uno\nJig-Model: modelo-x\nJig-Human: Ana <ana>\nJig-Manifest: abc\nJig-Reverts: @2\n";
    let p = parse_message(message);
    assert_eq!(p.motive, "revierte @2");
    assert_eq!(p.task, "tarea con salto");
    assert_eq!(p.agent.as_deref(), Some("agente uno"));
    assert_eq!(p.model.as_deref(), Some("modelo-x"));
    assert_eq!(p.human.as_deref(), Some("Ana <ana>"));
    assert_eq!(p.manifest.as_deref(), Some("abc"));
    assert_eq!(p.reverts, Some(2));
    // Trailers are only trailers at the end, after a blank line.
    let inline = parse_message("Jig-Agent: x\nsigue el texto");
    assert_eq!(inline.agent, None);
}

#[test]
fn authors_come_from_trailers_or_from_the_git_author() {
    let default = Author {
        agent: "agent".into(),
        model: None,
        human: None,
        responsible: None,
    };
    let from_git = Dossier {
        git: Some(GitOrigin {
            claimed: None,
            merged: Vec::new(),
            commit: "a".repeat(40),
            author: "Ana Pérez <ana@x.org> 1600000000 +0200".into(),
            committer: "Ana Pérez <ana@x.org> 1600000000 +0200".into(),
            message: "hola\n".into(),
        }),
        ..Dossier::default()
    };
    let a = author_for(&from_git, default.clone());
    assert_eq!(
        (a.agent.as_str(), a.human.as_deref()),
        ("git", Some("Ana Pérez"))
    );
    let mut mirrored = from_git.clone();
    mirrored.git.as_mut().unwrap().message =
        "x\n\nJig-Tx: @1\nJig-Agent: bot\nJig-Model: m1\n".into();
    let b = author_for(&mirrored, default.clone());
    assert_eq!(
        (b.agent.as_str(), b.model.as_deref(), b.human),
        ("bot", Some("m1"), None)
    );
    assert_eq!(author_for(&Dossier::default(), default.clone()), default);
    for claimed in ["jigd", "JigD", "ｊｉｇｄ", "jigd/x"] {
        mirrored.git.as_mut().unwrap().message =
            format!("x\n\nJig-Tx: @2\nJig-Agent: {claimed}\nJig-Reverts: @1\n");
        let c = author_for(&mirrored, default.clone());
        assert_eq!(
            (c.agent.as_str(), c.human.as_deref()),
            ("git", Some("Ana Pérez")),
            "{claimed}"
        );
    }
    assert_eq!(ident_name("<solo@correo> 1 +0000"), "solo@correo");
    assert_eq!(ident_seconds("Ana <a@b> 1600000000 +0200"), 1_600_000_000);
}

#[test]
fn an_import_keeps_the_sha_of_every_commit_and_answers_both_ways() {
    use std::process::Command;
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args([
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@e",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .ok()?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    if git(&["init", "-q", "-b", "main"]).is_none() {
        eprintln!("AVISO: git no está instalado; se salta la prueba");
        return;
    }
    let commit = |name: &str| {
        std::fs::write(repo.path().join(name), name).unwrap();
        git(&["add", "-A"]).unwrap();
        git(&["commit", "-q", "-m", name]).unwrap();
        git(&["rev-parse", "HEAD"]).unwrap()
    };
    let first = commit("uno");
    git(&["checkout", "-q", "-b", "rama"]).unwrap();
    let side = commit("lado");
    git(&["checkout", "-q", "main"]).unwrap();
    let second = commit("dos");
    git(&["merge", "-q", "--no-ff", "-m", "fusión", "rama"]).unwrap();
    let merge = git(&["rev-parse", "HEAD"]).unwrap();

    let server = crate::server::Server::open(home.path(), work.path()).unwrap();
    let call = |op: &str, args: Value| {
        let line = json!({"id": "", "op": op, "args": args}).to_string();
        let reply = server.handle_line(line.as_bytes());
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].clone()
    };
    call("git_import", json!({"project": "g", "repo": repo.path()}));

    let index = call("git_index", json!({"project": "g"}));
    let entries = index["entries"].as_array().unwrap();
    let origins: Vec<&Value> = entries.iter().map(|e| &e["origin_commit"]).collect();
    assert_eq!(origins, [&json!(first), &json!(second), &json!(merge)]);
    assert_eq!(entries[2]["origin_merged"], json!([side]));
    assert_eq!(
        call("show", json!({"project": "g", "tx": 2}))["origin_commit"],
        json!(second)
    );

    let found = call(
        "git_index",
        json!({"project": "g", "origin": [&second[..12], side, "0000000"]}),
    );
    assert_eq!(found["matches"][0]["tx"], 2, "{found}");
    assert_eq!(found["matches"][0]["merged"], false);
    assert_eq!(found["matches"][1]["tx"], 3);
    assert_eq!(found["matches"][1]["merged"], true);
    assert_eq!(found["missing"], json!(["0000000"]));

    call(
        "git_import",
        json!({"project": "s", "repo": repo.path(), "history": false}),
    );
    let found = call("git_index", json!({"project": "s", "origin": merge}));
    assert_eq!(found["matches"][0]["tx"], 1, "{found}");
}

/// The tree an import without history compares with is that of the repository's format.
#[test]
fn a_sha256_repository_is_imported_with_and_without_history() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut cmd = git(Some(repo.path()));
        cmd.args(["-c", "user.name=a", "-c", "user.email=a@e"])
            .args(args);
        run_git(cmd, "test").unwrap().trim().to_string()
    };
    run(&["init", "-q", "-b", "main", "--object-format=sha256"]);
    std::fs::write(repo.path().join("uno"), "uno").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "uno"]);
    let head = run(&["rev-parse", "HEAD"]);
    assert_eq!(head.len(), 64);

    let server = crate::server::Server::open(home.path(), work.path()).unwrap();
    let call = |op: &str, args: Value| {
        let reply = server.handle_value(json!({"id": "", "op": op, "args": args}));
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].clone()
    };
    for (project, history) in [("with", true), ("without", false)] {
        call(
            "git_import",
            json!({"project": project, "repo": repo.path(), "history": history}),
        );
        let shown = call("show", json!({"project": project, "tx": 1}));
        assert_eq!(shown["origin_commit"], json!(head), "{project}");
    }
}

#[test]
fn a_pushed_tree_never_writes_outside_the_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, root, outside) = (
        tmp.path().join("repo"),
        tmp.path().join("folder"),
        tmp.path().join("outside"),
    );
    for dir in [&repo, &root, &outside.join("sub")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(outside.join("sub/keep"), "mine").unwrap();
    std::fs::write(repo.join("blob"), "attack").unwrap();
    let run = |args: &[&str]| {
        let mut cmd = git(Some(&repo));
        cmd.args(args);
        run_git(cmd, "test").unwrap()
    };
    run(&["init", "-q"]);
    let sha = run(&["hash-object", "-w", "blob"]).trim().to_string();
    jig_fs::os::symlink(&outside, root.join("A")).unwrap();
    let mut cat = CatFile::open(&repo).unwrap();
    for (status, path) in [
        (b'A', "a/sub"),
        (b'A', "A/sub/keep"),
        (b'D', "A/sub/keep"),
        (b'A', "../outside/sub/keep"),
        (b'A', ".git/config"),
        (b'A', "x/.GIT/hooks/pre-commit"),
        (b'A', "x/.git /config"),
        (b'A', "x/.g\u{200c}it/config"),
        (b'A', "x/git~1/config"),
    ] {
        let raw = Raw {
            old_mode: "100644".into(),
            new_mode: "100644".into(),
            new_sha: sha.clone(),
            status,
            path: path.into(),
        };
        let _ = write_into_folder(&root, &root.with_extension("rename"), &mut cat, &[raw]);
        assert_eq!(
            std::fs::read_to_string(outside.join("sub/keep")).unwrap(),
            "mine",
            "{path}"
        );
    }
    assert!(!root.join(".git").exists() && !root.join("x").exists());
}

#[test]
fn a_pushed_rename_of_a_directorys_spelling_keeps_what_is_inside() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, root) = (tmp.path().join("repo"), tmp.path().join("folder"));
    for dir in [&repo, &root.join("Dir")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(repo.join("blob"), "new").unwrap();
    let run = |args: &[&str]| {
        let mut cmd = git(Some(&repo));
        cmd.args(args);
        run_git(cmd, "test").unwrap()
    };
    run(&["init", "-q"]);
    let sha = run(&["hash-object", "-w", "blob"]).trim().to_string();
    std::fs::write(root.join("Dir/one"), "old").unwrap();
    std::fs::write(root.join("Dir/.DS_Store"), "x").unwrap();
    let mut cat = CatFile::open(&repo).unwrap();
    let raws: Vec<Raw> = [(b'D', "Dir/one"), (b'A', "dir/one")]
        .into_iter()
        .map(|(status, path)| Raw {
            old_mode: "100644".into(),
            new_mode: "100644".into(),
            new_sha: sha.clone(),
            status,
            path: path.into(),
        })
        .collect();
    write_into_folder(&root, &root.with_extension("rename"), &mut cat, &raws).unwrap();
    let names: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        std::fs::read_to_string(root.join("dir/one")).unwrap(),
        "new"
    );
    // One directory where the disk folds names; where not, the old one keeps its junk.
    if jig_fs::folds_names(&root).unwrap() {
        assert_eq!(names, ["dir"]);
        assert!(root.join("dir/.DS_Store").exists());
    } else {
        assert!(root.join("Dir/.DS_Store").exists() && !root.join("Dir/one").exists());
    }
}
