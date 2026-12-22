//! The caps of `project_copy`, against a real listener, with the tokens a web client signs:
//! `sub` and `human` of the person it acts for, or its own `sub` and no `human`.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::e2e::{Client, Fixture};

/// A token of the web on behalf of `person`.
fn behalf(person: &'static str) -> Client {
    let mut c = Client::new("all:read all:create");
    c.sub = person;
    c.human = Some(person);
    c
}

/// Asks for a copy and waits for the answer: `(status, body)`.
fn copy(fx: &Fixture, who: &Client, from: &str, to: &str) -> (u16, Value) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let args = json!({"project": from, "as": to});
        let r = fx.call(who, false, "project_copy", args).await;
        (r.status, r.json())
    })
}

fn until_running(fx: &Fixture, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while fx.server.copies.running() != n {
        assert!(Instant::now() < deadline, "never {n} copies at once");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_service_never_takes_every_place_and_a_cap_of_zero_is_refused() {
    let service = |copies: &str| {
        format!(
            "[net.limits]\ncopies = 3\n[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"client-1\"\nsub = \"web-app\"\n{copies}",
            super::ISS
        )
    };
    let fx = Fixture::start(&service("copies = 50\n"), "");
    let config = crate::net::load_net_config(fx.home.path(), None)
        .unwrap()
        .unwrap();
    assert_eq!(config.limits.exempt[0].copies, 2);
    let path = fx.home.path().join("jigd.toml");
    let good = std::fs::read_to_string(&path).unwrap();
    for (from, to) in [
        ("copies = 50", "copies = 0"),
        ("copies = 3", "copies = 0"),
        ("copies = 3", "copies_per_identity = 0"),
    ] {
        std::fs::write(&path, good.replacen(from, to, 1)).unwrap();
        let refused = crate::net::load_net_config(fx.home.path(), None);
        let why = refused.map(|_| ()).unwrap_err().message;
        assert!(why.contains("no puede ser 0"), "{to}: {why}");
    }
    std::fs::write(
        &path,
        good.replacen("copies = 3", "copies = 3\ncopy_wait_s = 9999", 1),
    )
    .unwrap();
    let config = crate::net::load_net_config(fx.home.path(), None)
        .unwrap()
        .unwrap();
    assert_eq!(config.limits.copies.wait, Duration::from_secs(60));
}

/// A `gc` that wants in after the copy took its place: the refusal comes before anything is staged.
#[test]
fn a_copy_refused_for_a_pending_collection_leaves_no_staging_behind() {
    let fx = Fixture::start("[net.limits]\ncopies = 1\ncopy_wait_s = 2\n", "");
    let demo = fx.server.project("demo").unwrap();
    let place = fx.server.copies.take("otro", None).unwrap();
    std::thread::scope(|s| {
        let fx = &fx;
        let asked = s
            .spawn(move || fx.local_raw("project_copy", json!({"project": "demo", "as": "copia"})));
        while fx.server.copies.waiting() != 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let pending = demo.ext.gate.collector_pending();
        drop(place);
        let answer = asked.join().unwrap();
        assert_eq!(answer["error"]["code"], "Busy", "{answer}");
        assert_eq!(answer["error"]["details"]["reason"], "copies", "{answer}");
        assert_eq!(answer["error"]["details"]["waited_s"], 2, "{answer}");
        drop(pending);
    });
    let left: Vec<String> = std::fs::read_dir(fx.home.path().join("projects"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn local_agents_share_a_system_user_and_do_not_refuse_each_other() {
    let fx = Fixture::start("[net.limits]\ncopy_wait_s = 0\n", "");
    let huge = fx.server.project("demo").unwrap();
    std::thread::scope(|s| {
        let stalled = huge.ext.gate.close();
        let fx = &fx;
        let ask = |to: &'static str| {
            move || fx.local_raw("project_copy", json!({"project": "demo", "as": to}))
        };
        let mut held = Vec::new();
        for (i, to) in ["uno", "dos", "tres", "cuatro"].into_iter().enumerate() {
            held.push(s.spawn(ask(to)));
            until_running(fx, i + 1);
        }
        // The total still holds.
        let refused = ask("cinco")();
        assert_eq!(refused["error"]["details"]["reason"], "copies", "{refused}");
        drop(stalled);
        for h in held {
            let answer = h.join().unwrap();
            assert_eq!(answer["ok"], true, "{answer}");
        }
    });
}

#[test]
fn copies_are_capped_per_person_and_in_total_and_a_stalled_one_blocks_no_other() {
    let fx = Fixture::start(
        &format!(
            "[net.limits]\ncopy_wait_s = 1\n[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"client-1\"\nsub = \"web-app\"\nrequests = 16\ncopies = 2\n",
            super::ISS
        ),
        "",
    );
    fx.local(
        "project_create",
        json!({"project": "otro", "files": [{"path": "a.txt", "content": "x\n"}]}),
    );
    let mut web = Client::new("all:read all:create");
    web.sub = "web-app";
    let huge = fx.server.project("demo").unwrap();
    std::thread::scope(|s| {
        // Every copy of `demo` stays half way while its gate is closed.
        let stalled = huge.ext.gate.close();
        let fx = &fx;
        let mut held = vec![s.spawn(move || copy(fx, &behalf("ana"), "demo", "ana-1").0)];
        until_running(fx, 1);

        assert_eq!(copy(fx, &behalf("bob"), "otro", "bob-1").0, 200);

        let asked = Instant::now();
        let (status, body) = copy(fx, &behalf("ana"), "otro", "ana-2");
        assert_eq!(status, 429, "{body}");
        assert_eq!(body["error"]["code"], "Busy", "{body}");
        assert_eq!(body["error"]["details"]["reason"], "identity_copies");
        assert!(asked.elapsed() >= Duration::from_secs(1), "it waited");

        // The web speaking for itself is one identity, with the higher cap of its entry.
        for (i, name) in ["web-1", "web-2"].into_iter().enumerate() {
            let web = &web;
            held.push(s.spawn(move || copy(fx, web, "demo", name).0));
            until_running(fx, i + 2);
        }
        let (status, body) = copy(fx, &web, "otro", "web-3");
        assert_eq!(status, 429, "{body}");
        assert_eq!(body["error"]["details"]["reason"], "identity_copies");

        // Four at once is the most there is, whoever asks.
        held.push(s.spawn(move || copy(fx, &behalf("carl"), "demo", "carl-1").0));
        until_running(fx, 4);
        let (status, body) = copy(fx, &behalf("dora"), "otro", "dora-1");
        assert_eq!(status, 429, "{body}");
        assert_eq!(body["error"]["details"]["reason"], "copies");

        drop(stalled);
        for h in held {
            assert_eq!(h.join().unwrap(), 200);
        }
    });
    assert_eq!(fx.server.copies.running(), 0);
}
