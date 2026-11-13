//! The slice-two credential implementation: configured headers, or none.
use super::{Credentials, Failure, Until};

pub(super) struct Static(pub(super) Vec<(String, String)>);

impl Credentials for Static {
    fn headers(&mut self, _until: Until<'_>) -> Result<Vec<(String, String)>, Failure> {
        Ok(self.0.clone())
    }

    fn refused(&mut self, _challenge: &str) {}
}
