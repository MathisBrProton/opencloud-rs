//! Which engine states deserve a Windows notification, and how often: only what needs the
//! user (conflicts, blocked deletions, full quota, expired session, lasting errors), each kind
//! at most once per period unless it gets worse.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::engine::EngineSnapshot;

/// Screen of the window a notification opens when clicked (`opencloud-rs:<target>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    Conflicts,
    Activity,
    Account,
}

impl Target {
    pub fn uri(self) -> &'static str {
        match self {
            Target::Conflicts => "opencloud-rs:conflicts",
            Target::Activity => "opencloud-rs:activity",
            Target::Account => "opencloud-rs:account",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
    pub target: Target,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    BlockedDeletes,
    Quota,
    Session,
    Failing,
}

/// Errors that last less than this are retried quietly.
const FAILING_GRACE: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Default)]
pub struct Notifier {
    seen_conflicts: usize,
    last_sent: HashMap<Kind, Instant>,
    failing_since: Option<Instant>,
}

impl Notifier {
    /// Notifications due for this new engine state (`now`: injectable for tests).
    pub fn on_snapshot(&mut self, s: &EngineSnapshot, now: Instant) -> Vec<Notification> {
        let mut out = Vec::new();
        let err = s.last_error.as_deref().unwrap_or("").to_lowercase();

        if s.conflict_count > self.seen_conflicts {
            let n = s.conflict_count;
            out.push(Notification {
                title: if n == 1 { "Un conflit à régler".into() } else { format!("{n} conflits à régler") },
                body: "Un fichier a changé ici et sur le serveur. Les deux versions sont gardées : \
                       choisissez laquelle conserver."
                    .into(),
                target: Target::Conflicts,
            });
        }
        self.seen_conflicts = s.conflict_count;

        if err.contains("anti-suppression") && self.due(Kind::BlockedDeletes, now, Duration::from_secs(3600)) {
            out.push(Notification {
                title: "Suppressions bloquées".into(),
                body: "Beaucoup de fichiers ont disparu d'un coup : rien n'a été supprimé sur le \
                       serveur. Vérifiez ce qui s'est passé."
                    .into(),
                target: Target::Activity,
            });
        }
        if err.contains("quota") && self.due(Kind::Quota, now, Duration::from_secs(6 * 3600)) {
            out.push(Notification {
                title: "Espace plein sur le serveur".into(),
                body: "Le quota est atteint : les nouveaux fichiers ne sont plus envoyés.".into(),
                target: Target::Activity,
            });
        }
        if err.contains("401") && self.due(Kind::Session, now, Duration::from_secs(6 * 3600)) {
            out.push(Notification {
                title: "Reconnexion nécessaire".into(),
                body: "La session OpenCloud a expiré : la synchronisation est arrêtée.".into(),
                target: Target::Account,
            });
        }

        if s.failed_items == 0 {
            self.failing_since = None;
        } else {
            let since = *self.failing_since.get_or_insert(now);
            if now.duration_since(since) >= FAILING_GRACE && self.due(Kind::Failing, now, Duration::from_secs(6 * 3600)) {
                out.push(Notification {
                    title: format!("{} élément(s) ne se synchronisent pas", s.failed_items),
                    body: "Les nouvelles tentatives échouent depuis plus de 30 minutes.".into(),
                    target: Target::Activity,
                });
            }
        }
        out
    }

    fn due(&mut self, kind: Kind, now: Instant, period: Duration) -> bool {
        match self.last_sent.get(&kind) {
            Some(t) if now.duration_since(*t) < period => false,
            _ => {
                self.last_sent.insert(kind, now);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(conflicts: usize, failed: usize, err: Option<&str>) -> EngineSnapshot {
        EngineSnapshot {
            conflict_count: conflicts,
            failed_items: failed,
            last_error: err.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn new_conflicts_notify_once() {
        let mut n = Notifier::default();
        let t = Instant::now();
        assert_eq!(n.on_snapshot(&snap(2, 0, None), t)[0].title, "2 conflits à régler");
        assert!(n.on_snapshot(&snap(2, 0, None), t).is_empty(), "same conflicts: quiet");
        assert!(n.on_snapshot(&snap(1, 0, None), t).is_empty(), "one settled: quiet");
        assert_eq!(n.on_snapshot(&snap(2, 0, None), t)[0].target, Target::Conflicts);
    }

    #[test]
    fn repeated_problems_are_rate_limited() {
        let mut n = Notifier::default();
        let t = Instant::now();
        let s = snap(0, 0, Some("Perso : sécurité anti-suppression massive, 40 suppressions distantes bloquées"));
        assert_eq!(n.on_snapshot(&s, t).len(), 1);
        assert!(n.on_snapshot(&s, t + Duration::from_secs(600)).is_empty());
        assert_eq!(n.on_snapshot(&s, t + Duration::from_secs(3700)).len(), 1);
        let q = snap(0, 0, Some("espace insuffisant sur le serveur (quota atteint)"));
        assert_eq!(n.on_snapshot(&q, t).len(), 1);
        let a = snap(0, 0, Some("Perso : unauthorized (401)"));
        assert_eq!(n.on_snapshot(&a, t)[0].target, Target::Account);
    }

    #[test]
    fn failing_items_wait_for_the_grace_period() {
        let mut n = Notifier::default();
        let t = Instant::now();
        assert!(n.on_snapshot(&snap(0, 3, None), t).is_empty());
        assert!(n.on_snapshot(&snap(0, 3, None), t + Duration::from_secs(600)).is_empty());
        assert_eq!(n.on_snapshot(&snap(0, 3, None), t + FAILING_GRACE).len(), 1);
        // Back to normal, then failing again: a new grace period.
        assert!(n.on_snapshot(&snap(0, 0, None), t + FAILING_GRACE * 2).is_empty());
        assert!(n.on_snapshot(&snap(0, 1, None), t + FAILING_GRACE * 2).is_empty());
    }
}
