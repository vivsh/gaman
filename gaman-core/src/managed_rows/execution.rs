//! Exact-one-row enforcement for managed writes and read-only ownership transitions.

use crate::migration_engine::{Executor, ExecutorError};
use crate::operations::Operation;

/// Operation-local execution semantics travel with the rendered SQL through expansion.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Execution {
    Ordinary,
    CheckedWrite,
    OwnershipGuard,
}

impl Execution {
    pub(crate) fn for_operation(operation: &Operation) -> Self {
        match operation {
            Operation::UpdateRow { old, new, .. } if super::update::removes_only(old, new) => {
                Self::OwnershipGuard
            }
            Operation::InsertRow { .. }
            | Operation::UpdateRow { .. }
            | Operation::DeleteRow { .. } => Self::CheckedWrite,
            _ => Self::Ordinary,
        }
    }

    pub(crate) async fn execute<E: Executor>(
        self,
        executor: &mut E,
        sql: &str,
    ) -> Result<(), ExecutorError> {
        let count = match self {
            Self::Ordinary => return executor.execute(sql).await,
            Self::CheckedWrite => executor.execute_affected(sql).await?,
            Self::OwnershipGuard => executor.fetch_strings(sql).await?.len() as u64,
        };
        ensure_one_affected(count)
    }
}

/// Rejects absent/stale rows and broken uniqueness for both writes and ownership guards.
pub(crate) fn ensure_one_affected(affected: u64) -> Result<(), ExecutorError> {
    match affected {
        1 => Ok(()),
        0 => Err(ExecutorError::Execute(
            "managed row expected-state precondition did not match".to_string(),
        )),
        affected => Err(ExecutorError::Execute(format!(
            "managed row integrity failure: expected one affected row, got {affected}"
        ))),
    }
}
