//! A splice built without `webtransport` has no WebTransport endpoint, so none of this is
//! reached: the lane's code reads the same in every build, and a page's ask is answered
//! `no-carrier`.

/// Built so that the splice reads the same without an endpoint; nothing makes one.
pub(super) enum WebTransport {}

pub(super) enum Carriers {}

pub(super) enum Endpoint {}

pub(super) enum CarrierSeat {}

#[derive(Clone)]
pub(super) enum CarrierLink {}

pub(super) type TokenKey = [u8; 32];

pub(super) fn open(config: WebTransport) -> std::io::Result<(Carriers, Endpoint)> {
    match config {}
}

impl Carriers {
    pub(super) fn origin(&self) -> &str {
        match *self {}
    }

    pub(super) fn is_rig(&self) -> bool {
        match *self {}
    }

    pub(super) fn carrier_url(&self) -> String {
        match *self {}
    }

    pub(super) fn cert_sha256(&self) -> Option<[u8; 32]> {
        match *self {}
    }

    pub(super) fn mint(
        &self,
        _: super::Key,
        _: [u8; 16],
        _: tokio::time::Instant,
    ) -> Option<(crate::lane::AttachToken, TokenKey)> {
        match *self {}
    }

    pub(super) fn forget(&self, _: &[TokenKey]) {
        match *self {}
    }
}

impl Endpoint {
    pub(super) fn serve(&mut self, _: std::sync::Arc<super::Hub>) {
        match *self {}
    }

    pub(super) fn stop(&self) {
        match *self {}
    }
}

impl CarrierSeat {
    pub(super) fn stop(&self) {
        match *self {}
    }

    #[allow(dead_code)]
    pub(super) fn link(&self) -> CarrierLink {
        match *self {}
    }
}

impl CarrierLink {
    pub(super) fn send(&self, _: bytes::Bytes) -> bool {
        match *self {}
    }
}
