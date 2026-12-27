//! `[net.limits]`: how many projects one identity (issuer URL and `sub`), its organization and the
//! whole server may hold, and how much their quotas add up to. The backups of deleted projects count
//! in the bytes until they go. A project with no recorded issuer (made on this machine, or from before
//! it was recorded) counts only for the whole server: a `sub` alone does not say whose it is, as two
//! issuers may know it. Counting and taking a place happen under one lock, and the place is held
//! until the project is served, so creations and copies at once cannot all pass the same count.

// lang:file

use jig_types::{msg, tr};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use jig_types::{ErrorCode, JigError};
use serde_json::json;

use crate::project::Owner;
use crate::server::Server;
use crate::util::{Args, Result};

/// A project being made: not served yet, but it already counts.
struct Pending {
    name: String,
    owner: Owner,
    quota: u64,
}

#[derive(Default)]
struct State {
    tickets: u64,
    pending: HashMap<u64, Pending>,
}

#[derive(Default)]
pub(crate) struct OwnerSlots {
    state: Mutex<State>,
}

impl OwnerSlots {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Projects and bytes of those of one identity, of its organization and of everybody.
#[derive(Default)]
struct Held {
    own: (u64, u64),
    org: (u64, u64),
    all: (u64, u64),
}

impl Held {
    fn add(&mut self, who: &Owner, of: Option<&Owner>, projects: u64, bytes: u64) {
        let add = |held: &mut (u64, u64)| {
            held.0 += projects;
            held.1 = held.1.saturating_add(bytes);
        };
        add(&mut self.all);
        let Some(of) = of else { return };
        if of.is(who) {
            add(&mut self.own);
        }
        if who.org.is_some() && of.org == who.org {
            add(&mut self.org);
        }
    }
}

/// Held from the check until the project is served, or its making failed. Empty for a caller without
/// caps.
#[must_use]
pub(crate) struct OwnerSlot<'a> {
    held: Option<(&'a OwnerSlots, u64)>,
}

impl Drop for OwnerSlot<'_> {
    fn drop(&mut self) {
        if let Some((slots, ticket)) = self.held.take() {
            slots.lock().pending.remove(&ticket);
        }
    }
}

impl Server {
    /// Takes a place for the project `name` of `quota` bytes, or says the identity has no more. The
    /// network says the caps (`owner_caps`) of who is short of `all:admin`.
    pub(crate) fn reserve_owner_caps(
        &self,
        args: &Args<'_>,
        name: &str,
        quota: Option<u64>,
    ) -> Result<OwnerSlot<'_>> {
        let (caps, Some(owner)) = (&args.0["owner_caps"], Owner::of(args)) else {
            return Ok(OwnerSlot { held: None });
        };
        if caps.is_null() {
            return Ok(OwnerSlot { held: None });
        }
        // Without a quota a project may grow without end: it cannot count against a cap in bytes.
        if caps["bytes"].is_u64() && quota.is_none() {
            return Err(JigError::new(
                ErrorCode::QuotaExceeded,
                msg!(
                    es: "este servidor no pone cuota a los proyectos nuevos ([intake] new_project_quota_mb = 0) y tu identidad tiene un tope de bytes: pide quota_bytes o que quien administra el servidor ponga la cuota",
                    en: "this server sets no quota on new projects ([intake] new_project_quota_mb = 0) and your identity has a byte limit: pass quota_bytes or ask the server administrator to set the quota"
                ).get(),
            )
            .with_details(json!({"reason": "unbounded_project"})));
        }
        let mut state = self.owner_slots.lock();
        let served = self.all_projects();
        let mut held = Held::default();
        for project in &served {
            let of = crate::project::owner_of(project.store.root_dir())?;
            held.add(&owner, of.as_ref(), 1, project.quota_bytes()?.unwrap_or(0));
        }
        // One already served whose place is not given back yet was counted above.
        for made in state.pending.values() {
            if !served.iter().any(|p| p.name == made.name) {
                held.add(&owner, Some(&made.owner), 1, made.quota);
            }
        }
        for (of, bytes) in crate::lifecycle::kept_backups(&self.home)? {
            held.add(&owner, of.as_ref(), 0, bytes);
        }
        let full = |(projects, bytes): (u64, u64), most: &str, most_bytes: &str| {
            let bytes = bytes.saturating_add(quota.unwrap_or(0));
            caps[most].as_u64().is_some_and(|most| projects >= most)
                || caps[most_bytes].as_u64().is_some_and(|most| bytes > most)
        };
        let refused = if full(held.own, "projects", "bytes") {
            Some((
                "projects_per_identity",
                msg!(es: "esta identidad", en: "this identity").get(),
                held.own,
            ))
        } else if owner.org.is_some() && full(held.org, "org_projects", "org_bytes") {
            Some((
                "projects_per_org",
                msg!(es: "tu organización", en: "your organization").get(),
                held.org,
            ))
        } else if full(held.all, "total_projects", "total_bytes") {
            Some((
                "projects_total",
                msg!(es: "este servidor", en: "this server").get(),
                held.all,
            ))
        } else {
            None
        };
        if let Some((reason, whose, (projects, bytes))) = refused {
            // What the whole server holds is not for a capped caller to learn.
            let figures = if reason == "projects_total" {
                String::new()
            } else {
                tr!(
                        es: " ({projects} proyectos, {} GiB contando las copias de borrados)",
                        en: " ({projects} projects, {} GiB counting the copies of deleted ones)",
                    bytes >> 30
                )
            };
            return Err(JigError::new(
                ErrorCode::QuotaExceeded,
                tr!(
                        es: "{whose} no admite otro proyecto{figures}: borra alguno o pídeselo a quien administra el servidor",
                        en: "{whose} takes no more projects{figures}: delete one or ask the server administrator"
                ),
            )
            .with_details(json!({"reason": reason})));
        }
        state.tickets += 1;
        let ticket = state.tickets;
        state.pending.insert(
            ticket,
            Pending {
                name: name.to_string(),
                owner,
                quota: quota.unwrap_or(0),
            },
        );
        Ok(OwnerSlot {
            held: Some((&self.owner_slots, ticket)),
        })
    }
}
