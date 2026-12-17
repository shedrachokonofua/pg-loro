//! Errors with stable SQLSTATEs so callers can branch on them.
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgLogLevel, PgSqlErrorCode};

#[derive(Clone, Copy, Debug)]
pub enum Code {
    /// 22P03: not a Loro blob / envelope, or a checksum failure.
    Corrupt,
    /// 22023: a well-formed argument with an unusable value.
    Invalid,
    /// 54000: a configured size or memory limit was exceeded.
    Limit,
    /// 40001: the caller's read version is stale for the paths it edits.
    Stale,
    /// 23514: the update touches containers the binding does not allow.
    Forbidden,
    /// 55000: the operation needs history the document no longer has.
    State,
    /// XX000
    Internal,
}

impl Code {
    fn sqlstate(self) -> PgSqlErrorCode {
        match self {
            Code::Corrupt => PgSqlErrorCode::ERRCODE_INVALID_BINARY_REPRESENTATION,
            Code::Invalid => PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
            Code::Limit => PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED,
            Code::Stale => PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE,
            Code::Forbidden => PgSqlErrorCode::ERRCODE_CHECK_VIOLATION,
            Code::State => PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE,
            Code::Internal => PgSqlErrorCode::ERRCODE_INTERNAL_ERROR,
        }
    }
}

pub fn fail(code: Code, msg: &str) -> ! {
    crate::metrics::bump_error();
    ErrorReport::new(code.sqlstate(), format!("pg_loro: {msg}"), "pg_loro")
        .report(PgLogLevel::ERROR);
    unreachable!()
}

pub fn fail_detail(code: Code, msg: &str, detail: &str) -> ! {
    crate::metrics::bump_error();
    ErrorReport::new(code.sqlstate(), format!("pg_loro: {msg}"), "pg_loro")
        .set_detail(detail)
        .report(PgLogLevel::ERROR);
    unreachable!()
}

pub trait OrFail<T> {
    fn or_fail(self, code: Code, msg: &str) -> T;
}

impl<T, E: std::fmt::Display> OrFail<T> for Result<T, E> {
    fn or_fail(self, code: Code, msg: &str) -> T {
        match self {
            Ok(v) => v,
            Err(e) => fail(code, &format!("{msg}: {e}")),
        }
    }
}

impl<T> OrFail<T> for Option<T> {
    fn or_fail(self, code: Code, msg: &str) -> T {
        match self {
            Some(v) => v,
            None => fail(code, msg),
        }
    }
}
