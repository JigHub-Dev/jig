//! The server's side of `affected` (contracts F7, F12): the logic itself is `jig_runner::affected`, shared with
//! every runner; here stays what needs the project's configuration, the zone `export`s.

pub(crate) use jig_runner::affected::*;

/// Which of the project's `[[zones]]` the changed paths (`A|M|D<TAB>path`) touch, as `export`s. With no
/// green to compare with (`unknown`), every zone counts as touched.
pub(crate) fn zone_exports(
    zones: &[crate::config::Zone],
    changed: &[String],
    unknown: bool,
) -> String {
    if zones.is_empty() {
        return String::new();
    }
    let paths: Vec<&str> = changed
        .iter()
        .map(|l| l.split_once('\t').map_or(l.as_str(), |(_, p)| p))
        .collect();
    let mut out = String::new();
    let mut touched = Vec::new();
    for z in zones {
        let hit = unknown || paths.iter().any(|p| z.globs.iter().any(|g| g.matches(p)));
        let name: String = z
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        out.push_str(&format!("export JIG_ZONE_{name}={}; ", u8::from(hit)));
        if hit {
            touched.push(z.name.clone());
        }
    }
    out.push_str(&format!(
        "export JIG_ZONES_TOUCHED={}; ",
        shell_quote(&touched.join(" "))
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;

    fn templates(
        run_affected: Option<&str>,
        run_touched: Option<&str>,
        repeat: u32,
    ) -> ProjectConfig {
        let toml = format!(
            "[commands]\ntest = \"battery\"\n[verify]\n{}{}repeat_touched = {repeat}\n",
            run_affected.map_or(String::new(), |t| format!("run_affected = {t:?}\n")),
            run_touched.map_or(String::new(), |t| format!("run_touched = {t:?}\n")),
        );
        toml::from_str::<ProjectConfig>(&toml).unwrap()
    }

    #[test]
    fn the_selection_tells_touched_from_dependents_and_old_outputs_are_all_touched() {
        let sel = parse_selection(&["-p", "a", "@dependents", "-p", "b", "@touched", "-p", "c"]);
        assert_eq!(sel.touched, ["-p", "a", "-p", "c"]);
        assert_eq!(sel.dependents, ["-p", "b"]);
        let old = parse_selection(&["x", "y"]);
        assert_eq!((old.touched.len(), old.dependents.len()), (2, 0));
    }

    #[test]
    fn the_answer_is_all_none_or_a_selection() {
        assert_eq!(parse_answer("ALL\n"), Ok(Picked::Full));
        assert_eq!(parse_answer(" NONE "), Ok(Picked::Nothing));
        assert!(parse_answer("").is_err());
        assert!(parse_answer("a NONE").is_err());
        assert_eq!(
            parse_answer("a @dependents b"),
            Ok(Picked::Run(Selection {
                touched: vec!["a".into()],
                dependents: vec!["b".into()]
            }))
        );
    }

    #[test]
    fn without_run_touched_the_command_is_what_it_always_was() {
        let cfg = templates(Some("go test {}"), None, 3);
        let v = cfg.verify_resolved().unwrap();
        let sel = parse_selection(&["a", "@dependents", "b"]);
        assert_eq!(
            v.templates().command(&sel).as_deref(),
            Some("go test 'a' 'b'")
        );
        let bare = templates(None, None, 1).verify_resolved().unwrap();
        assert_eq!(
            bare.templates().command(&sel).as_deref(),
            Some("battery 'a' 'b'")
        );
        // Without a template or a battery there is nothing to run.
        let none = Templates {
            run_affected: None,
            run_touched: None,
            repeat: 1,
            battery: None,
        };
        assert_eq!(none.command(&sel), None);
    }

    #[test]
    fn with_run_touched_only_what_the_change_touches_is_repeated() {
        let v = templates(Some("go test {}"), Some("go test -count={repeat} {}"), 3)
            .verify_resolved()
            .unwrap();
        let t = v.templates();
        let sel = parse_selection(&["a", "@dependents", "b", "c"]);
        assert_eq!(
            t.command(&sel).as_deref(),
            Some("go test 'b' 'c' && go test -count=3 'a'")
        );
        // Nothing depends on it, or nothing is touched directly: one part only.
        assert_eq!(
            t.command(&parse_selection(&["a"])).as_deref(),
            Some("go test -count=3 'a'")
        );
        assert_eq!(
            t.command(&parse_selection(&["@dependents", "b"]))
                .as_deref(),
            Some("go test 'b'")
        );
        let plan = t.plan("export JIG_ZONE_X=1; ", &sel).unwrap();
        assert!(
            plan.env.starts_with("export JIG_ZONE_X=1; "),
            "{}",
            plan.env
        );
        assert!(plan.env.contains("JIG_TOUCHED='a'") && plan.env.contains("JIG_DEPENDENTS='b c'"));
        assert!(plan.env.contains("JIG_REPEAT_TOUCHED=3"));
    }

    #[test]
    fn zones_are_told_touched_or_not() {
        let cfg: ProjectConfig = toml::from_str(
            "[[zones]]\nname = \"web\"\npaths = [\"web/**\"]\ngate = false\n[[zones]]\nname = \"back-end\"\npaths = [\"backend/**\"]\ngate = false\n",
        )
        .unwrap();
        let zones = cfg.zone_list().unwrap();
        assert!(zones.iter().all(|z| z.command.is_none()), "no gate");
        let only_back = vec!["M\tbackend/x.go".to_string()];
        let env = zone_exports(&zones, &only_back, false);
        assert!(
            env.contains("JIG_ZONE_WEB=0") && env.contains("JIG_ZONE_BACK_END=1"),
            "{env}"
        );
        assert!(env.contains("JIG_ZONES_TOUCHED='back-end'"), "{env}");
        // No green to compare with: everything counts as touched.
        let env = zone_exports(&zones, &[], true);
        assert!(
            env.contains("JIG_ZONE_WEB=1") && env.contains("'web back-end'"),
            "{env}"
        );
        assert_eq!(zone_exports(&[], &only_back, false), "");
    }
}
