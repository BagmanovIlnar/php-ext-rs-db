//! Transaction model shared by the drivers (bug.md §12B): the nesting level, the
//! physical-transaction flag, the PostgreSQL "aborted" flag and the savepoint
//! stack live in **one** place — inside the physical connection — with the
//! transition rules below. The PHP layer only reads [`TxSnapshot`]s, so it can
//! never drift from what the driver actually did.

/// Read-only view for the PHP layer (`inTransaction()`, `getTransactionLevel()`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxSnapshot {
    /// 0 = no explicit transaction, 1 = `beginTransaction()`, 2+ = nested.
    pub level: u32,
    /// A physical transaction is open (explicit, or implicitly after a statement).
    pub physical_active: bool,
    /// PostgreSQL: the transaction is aborted (`25P02`) until `ROLLBACK`.
    pub failed: bool,
}

#[derive(Debug)]
struct Savepoint {
    name: String,
    /// Counts towards the nesting level (`beginTransaction()` nesting) — as
    /// opposed to a user-named savepoint.
    nested: bool,
}

/// Driver-owned transaction bookkeeping (see the module docs).
#[derive(Debug, Default)]
pub struct TransactionState {
    level: u32,
    physical_active: bool,
    failed: bool,
    savepoints: Vec<Savepoint>,
}

impl TransactionState {
    pub fn snapshot(&self) -> TxSnapshot {
        TxSnapshot {
            level: self.level,
            physical_active: self.physical_active,
            failed: self.failed,
        }
    }

    pub fn physical_active(&self) -> bool {
        self.physical_active
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    /// A statement ran (or a `BEGIN` was sent): a physical transaction is open.
    pub fn statement_executed(&mut self) {
        self.physical_active = true;
    }

    /// A statement failed while a transaction was open.
    pub fn statement_failed(&mut self, aborted: bool) {
        if self.physical_active && aborted {
            self.failed = true;
        }
    }

    /// `beginTransaction()` at level 0. Nothing is sent: a transaction that a
    /// previous statement opened implicitly simply continues, so the
    /// application's savepoints of it stay valid on the server and stay known
    /// here (forgetting them made `rollBackTo()` refuse a savepoint that
    /// exists). The internal statement / block savepoints ended with their
    /// operations; nested ones cannot exist at level 0.
    pub fn began(&mut self) {
        self.level = 1;
        self.savepoints
            .retain(|s| !s.nested && !s.name.starts_with("RSDB_"));
        self.physical_active = true;
    }

    /// Nested `beginTransaction()`: `SAVEPOINT name`, level + 1.
    pub fn nested(&mut self, name: &str) {
        self.savepoints.push(Savepoint {
            name: name.to_string(),
            nested: true,
        });
        self.level += 1;
        self.physical_active = true;
    }

    /// User-named savepoint: no effect on the level.
    pub fn named(&mut self, name: &str) {
        self.savepoints.push(Savepoint {
            name: name.to_string(),
            nested: false,
        });
        self.physical_active = true;
    }

    /// `RELEASE SAVEPOINT name`. Returns `false` when the name is unknown.
    /// PostgreSQL discards every savepoint created after `name` together with
    /// it (`discards_followers`); Oracle has no RELEASE SAVEPOINT — the
    /// bookkeeping only forgets the name, later savepoints stay valid there.
    pub fn released(&mut self, name: &str, discards_followers: bool) -> bool {
        match self.savepoints.iter().rposition(|s| s.name == name) {
            Some(i) => {
                let end = if discards_followers {
                    self.savepoints.len()
                } else {
                    i + 1
                };
                let dropped: Vec<Savepoint> = self.savepoints.drain(i..end).collect();
                self.level -= dropped.iter().filter(|s| s.nested).count() as u32;
                true
            }
            None => false,
        }
    }

    /// `ROLLBACK TO SAVEPOINT name`: everything *after* it is gone, the
    /// savepoint itself stays (usable again, PostgreSQL and Oracle semantics),
    /// and the aborted flag clears.
    pub fn rolled_back_to(&mut self, name: &str) -> bool {
        match self.savepoints.iter().rposition(|s| s.name == name) {
            Some(i) => {
                let dropped: Vec<Savepoint> = self.savepoints.drain(i + 1..).collect();
                self.level -= dropped.iter().filter(|s| s.nested).count() as u32;
                self.failed = false;
                true
            }
            None => false,
        }
    }

    pub fn has_savepoint(&self, name: &str) -> bool {
        self.savepoints.iter().any(|s| s.name == name)
    }

    /// `COMMIT` / `ROLLBACK`: everything ends.
    pub fn ended(&mut self) {
        self.level = 0;
        self.physical_active = false;
        self.failed = false;
        self.savepoints.clear();
    }

    /// The session died; the server rolled back on its own.
    pub fn connection_lost(&mut self) {
        self.ended();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_levels_and_release() {
        let mut tx = TransactionState::default();
        tx.began();
        assert_eq!(tx.snapshot().level, 1);
        tx.nested("RSDB_1_2");
        tx.named("user_sp");
        assert_eq!(tx.snapshot().level, 2);
        assert!(tx.released("user_sp", true));
        assert_eq!(tx.snapshot().level, 2);
        assert!(tx.released("RSDB_1_2", true));
        assert_eq!(tx.snapshot().level, 1);
        assert!(!tx.released("nope", true));
    }

    #[test]
    fn release_discards_followers_on_postgres_only() {
        let mut tx = TransactionState::default();
        tx.began();
        tx.named("sp1");
        tx.nested("n2");
        tx.nested("n3");
        assert!(tx.released("sp1", true)); // PostgreSQL: n2 and n3 went with sp1
        assert_eq!(tx.snapshot().level, 1);
        assert!(!tx.released("n3", true));
        tx.named("sp1");
        tx.nested("n2");
        assert!(tx.released("sp1", false)); // Oracle: n2 is still there
        assert_eq!(tx.snapshot().level, 2);
        assert!(tx.rolled_back_to("n2"));
    }

    #[test]
    fn rollback_to_clears_abort_and_levels() {
        let mut tx = TransactionState::default();
        tx.began();
        tx.nested("a");
        tx.nested("b");
        tx.statement_failed(true);
        assert!(tx.failed());
        assert!(tx.rolled_back_to("a")); // b is gone, a itself stays
        assert_eq!(tx.snapshot().level, 2);
        assert!(tx.released("a", true)); // explicit release ends a's nesting level
        assert_eq!(tx.snapshot().level, 1);
        assert!(!tx.failed());
        tx.ended();
        assert_eq!(tx.snapshot(), TxSnapshot::default());
    }

    #[test]
    fn began_keeps_the_applications_savepoints_of_an_implicit_transaction() {
        let mut tx = TransactionState::default();
        tx.statement_executed();
        tx.named("RSDB_STMT");
        tx.named("before_begin");
        tx.named("RSDB_BLK");
        tx.began();
        assert_eq!(tx.snapshot().level, 1);
        assert!(tx.has_savepoint("before_begin"));
        assert!(!tx.has_savepoint("RSDB_STMT"));
        assert!(!tx.has_savepoint("RSDB_BLK"));
        assert!(tx.rolled_back_to("before_begin"));
        tx.ended();
        assert!(!tx.has_savepoint("before_begin"));
    }

    #[test]
    fn failed_only_inside_transaction() {
        let mut tx = TransactionState::default();
        tx.statement_failed(true);
        assert!(!tx.failed());
        tx.statement_executed();
        tx.statement_failed(true);
        assert!(tx.failed());
    }
}
