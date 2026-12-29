use crate::{Error, Identity, Record, Result, Write};
/// No fallback storage or software provider on unsupported platforms.
pub enum Workspace {}
impl Workspace {
    pub fn temporary() -> Result<Self> {
        Err(Error::Unavailable)
    }
    pub fn open(&self) -> Result<Identity> {
        match *self {}
    }
}
pub(super) enum Store {}
impl Store {
    pub fn read(&mut self) -> Result<Record> {
        match *self {}
    }
    pub fn write(&mut self, _: &Record, _: Write) -> Result<()> {
        match *self {}
    }
    pub fn check(&self) -> Result<()> {
        match *self {}
    }
    pub fn unpin(&mut self) {
        match *self {}
    }
}
#[test]
fn no_platform_fallback() {
    assert_eq!(Workspace::temporary().err(), Some(Error::Unavailable));
    assert_eq!(Identity::production().err(), Some(Error::Unavailable));
}
