//! Loopback and reserved-port guards for all test-harness sockets.
//!
//! Every address the harness listens on, forwards to, or dials passes through
//! this module first.

use std::net::SocketAddr;

use crate::error::Error;

/// Reserved local port that the test harness must never bind or dial.
pub(crate) const OWNER_PORT: u16 = 3456;

/// Refuses the reserved local port. `role` names what the port was for.
pub(crate) fn refuse_owner_port(port: u16, role: &'static str) -> Result<(), Error> {
    if port == OWNER_PORT {
        Err(Error::OwnerPort { role })
    } else {
        Ok(())
    }
}

/// Refuses an address off this machine, or on the reserved port.
pub(crate) fn refuse_address(addr: SocketAddr, role: &'static str) -> Result<(), Error> {
    if !addr.ip().is_loopback() {
        return Err(Error::NotLoopback { role, addr });
    }
    refuse_owner_port(addr.port(), role)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn the_reserved_port_is_refused_for_every_role() {
        assert!(matches!(
            refuse_owner_port(OWNER_PORT, "the proxy port"),
            Err(Error::OwnerPort { .. })
        ));
        let owner = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, OWNER_PORT));
        assert!(matches!(
            refuse_address(owner, "the upstream"),
            Err(Error::OwnerPort { .. })
        ));
        assert!(refuse_owner_port(OWNER_PORT + 1, "the proxy port").is_ok());
    }

    #[test]
    fn an_address_off_this_machine_is_refused() {
        let elsewhere = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 8080));
        assert!(matches!(
            refuse_address(elsewhere, "the upstream"),
            Err(Error::NotLoopback { .. })
        ));
    }
}
