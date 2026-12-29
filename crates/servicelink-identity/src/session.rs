use crate::{Error, Identity, ReadySigner, Result};
use servicelink_core::{Client, Delivery, Error as CoreError, Update, VerifiedTransport};
use std::sync::Weak;

/// A single native connection. Keep it on the identity owner task. Every step
/// requires the original, still unlocked identity. Never expose the raw Client.
pub struct Session<T: VerifiedTransport> {
    pub(super) client: Client<T, ReadySigner>,
    pub(super) ticket: Weak<()>,
}
impl<T: VerifiedTransport> Session<T> {
    fn step<R>(
        &mut self,
        identity: &mut Identity,
        f: impl FnOnce(&mut Client<T, ReadySigner>) -> std::result::Result<R, CoreError>,
    ) -> Result<R> {
        if !identity
            .session
            .as_ref()
            .is_some_and(|(ticket, _)| self.ticket.ptr_eq(&std::sync::Arc::downgrade(ticket)))
        {
            self.close();
            return Err(Error::Locked);
        }
        identity.check_open().inspect_err(|_| self.close())?;
        // Keep filesystem and account checks outside the nonblocking signer.
        let result = f(&mut self.client);
        if let Err(error) = result {
            if matches!(
                error,
                CoreError::Revoked
                    | CoreError::Expired
                    | CoreError::Binding
                    | CoreError::Clock
                    | CoreError::Signing
            ) {
                identity.lock();
                self.close();
            }
            return Err(Error::Protocol(error));
        }
        identity.check_open().inspect_err(|_| self.close())?;
        result.map_err(Error::Protocol)
    }
    pub fn poll(&mut self, identity: &mut Identity) -> Result<Option<Delivery>> {
        self.step(identity, Client::poll)
    }
    pub fn accept(&mut self, identity: &mut Identity, delivery: Delivery) -> Result<Update> {
        self.step(identity, |c| c.accept(delivery))
    }
    pub fn status(&mut self, identity: &mut Identity) -> Result<()> {
        self.step(identity, Client::status)
    }
    pub fn events(&mut self, identity: &mut Identity, last: u16) -> Result<()> {
        self.step(identity, |c| c.events(last))
    }
    pub fn close(&mut self) {
        self.client.close();
    }
}
