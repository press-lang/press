use std::sync::Arc;

use crate::value::{Error, PressResult, Value};

pub(crate) type Handler = Arc<dyn Fn(&[Value], u64) -> PressResult + Send + Sync>;

/// What one plugin call looks like to a handler.
pub struct Call<'a> {
    /// Arguments, already decoded from the wire.
    pub args: &'a [Value],
    /// Correlation id of this call. Needed by [`crate::start_callback`].
    pub id: u64,
}

impl Call<'_> {
    /// Argument `index` as a string.
    pub fn str(&self, index: usize) -> Option<&str> {
        self.args.get(index).and_then(Value::as_str)
    }

    /// Argument `index` as a number.
    pub fn number(&self, index: usize) -> Option<f64> {
        self.args.get(index).and_then(Value::as_number)
    }

    /// Argument `index` as a boolean.
    pub fn boolean(&self, index: usize) -> Option<bool> {
        self.args.get(index).and_then(Value::as_bool)
    }

    /// Argument `index`, or a Press error naming what was expected.
    pub fn require_str(&self, index: usize, what: &str) -> Result<&str, Error> {
        self.str(index)
            .ok_or_else(|| Error::new(format!("expected a string for {what}")))
    }

    pub fn require_number(&self, index: usize, what: &str) -> Result<f64, Error> {
        self.number(index)
            .ok_or_else(|| Error::new(format!("expected a number for {what}")))
    }

    pub fn require_bool(&self, index: usize, what: &str) -> Result<bool, Error> {
        self.boolean(index)
            .ok_or_else(|| Error::new(format!("expected a boolean for {what}")))
    }
}
