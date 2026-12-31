//! Local-address rotation and per-domain address-block exclusion for pool
//! Sessions (ADR 0044): assigns each newly opened Session an address ordinal
//! outside blocks retired on its domain, tracks blocks blocked without a proxy,
//! and preserves a replaced Session's local address behind a proxy.

use std::net::IpAddr;
use std::sync::Arc;

use goodfetch_engine::local_addresses::{
    BlockSizes, Host, Rotation, SessionAddresses, Unavailable, block_of,
};
use goodfetch_protocol::page::SessionId;

use super::{SessionPool, id, key};
use crate::labels::PoolKey;

/// How many positions of the rotation a Session opening for a domain with
/// blocked blocks looks through for one outside them.
const SEARCHED: u64 = 1024;

/// How a crawl's Sessions take local addresses (ADR 0044): the Run's
/// rotation over `egress.local_addresses`, the block sizes it spreads them
/// over, the host that holds them, and whether the Run's Sessions send
/// through a proxy.
pub struct LocalAddressing {
    rotation: Rotation,
    blocks: BlockSizes,
    host: Arc<dyn Host>,
    proxied: bool,
}

impl std::fmt::Debug for LocalAddressing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalAddressing")
            .field("rotation", &self.rotation)
            .field("blocks", &self.blocks)
            .field("proxied", &self.proxied)
            .finish_non_exhaustive()
    }
}

impl LocalAddressing {
    /// Sessions taking `rotation`'s addresses on `host`, in blocks of
    /// `blocks`, sending through a proxy when `proxied`.
    pub fn new(rotation: Rotation, blocks: BlockSizes, host: Arc<dyn Host>, proxied: bool) -> Self {
        Self {
            rotation,
            blocks,
            host,
            proxied,
        }
    }

    /// The addresses of the rotation's `ordinal`-th position.
    fn at(&self, ordinal: u64) -> Result<SessionAddresses, Unavailable> {
        self.rotation.session(self.host.as_ref(), ordinal)
    }
}

/// A Session opened for a domain whose every block was blocked there, so
/// it rotated within one (ADR 0044).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rotated {
    /// The Session.
    pub session: SessionId,
    /// The domain key it opened for.
    pub domain_key: String,
}

impl SessionPool {
    /// The pools, their Sessions taking local addresses as `local` says.
    #[must_use]
    pub fn with_local_addresses(self, local: LocalAddressing) -> Self {
        Self {
            local: Some(local),
            ..self
        }
    }

    /// The local addresses the open Session `session` holds: `None`
    /// without `egress.local_addresses`.
    ///
    /// # Errors
    ///
    /// [`Unavailable`] when the host no longer holds them, such as an
    /// interface that lost its addresses.
    pub fn local_addresses(
        &self,
        session: &SessionId,
    ) -> Option<Result<SessionAddresses, Unavailable>> {
        let local = self.local.as_ref()?;
        Some(local.at(self.address_ordinal(session)?))
    }

    /// The position of the Run's rotation the open Session `session` takes
    /// its local addresses from, which its browser context's egress relay
    /// binds too, so each of its requests leaves from one address: `None`
    /// without `egress.local_addresses`.
    pub fn address_ordinal(&self, session: &SessionId) -> Option<u64> {
        self.local.as_ref()?;
        let (pool, position) = key(session);
        self.pools
            .get(&pool)?
            .open
            .get(&position)?
            .stored
            .address_ordinal
    }

    /// Whether the open Session at `position` of `pool` takes its local
    /// addresses, with no proxy, from a block blocked on `domain_key`.
    pub(super) fn in_blocked_block(&self, pool: &PoolKey, position: u64, domain_key: &str) -> bool {
        let Some(local) = self.local.as_ref().filter(|local| !local.proxied) else {
            return false;
        };
        let Some(blocked) = self
            .blocked
            .get(domain_key)
            .filter(|blocked| !blocked.is_empty())
        else {
            return false;
        };
        let ordinal = self
            .pools
            .get(pool)
            .and_then(|sessions| sessions.open.get(&position))
            .and_then(|open| open.stored.address_ordinal);
        ordinal
            .and_then(|ordinal| local.at(ordinal).ok())
            .is_some_and(|addresses| {
                blocks_of(addresses, local.blocks)
                    .iter()
                    .any(|block| blocked.contains(block))
            })
    }

    /// The rotation's position the Session at `(pool, position)`, opening for a
    /// request on `domain_key`, takes its local addresses from: through a
    /// proxy, that of the Session a block retired there, if any; else the
    /// next one whose addresses lie outside every block blocked there,
    /// within [`SEARCHED`] positions, or the next one, noted as rotating
    /// within a block, when none does.
    pub(super) fn opening_ordinal(
        &mut self,
        pool: &PoolKey,
        position: u64,
        domain_key: &str,
    ) -> Option<u64> {
        let local = self.local.as_ref()?;
        if local.proxied
            && let Some(ordinal) = self.replaced.remove(domain_key)
        {
            return Some(ordinal);
        }
        let next = self.next_ordinal;
        let ordinal = match self.blocked.get(domain_key) {
            Some(blocked) if !blocked.is_empty() => {
                let outside = (next..next.saturating_add(SEARCHED)).find(|ordinal| {
                    local.at(*ordinal).is_ok_and(|addresses| {
                        blocks_of(addresses, local.blocks)
                            .iter()
                            .all(|block| !blocked.contains(block))
                    })
                });
                outside.unwrap_or_else(|| {
                    self.rotated.push(Rotated {
                        session: id(pool, position),
                        domain_key: domain_key.to_owned(),
                    });
                    next
                })
            }
            _ => next,
        };
        self.next_ordinal = ordinal.saturating_add(1);
        Some(ordinal)
    }

    /// Keeps what a block on `domain_key` met by the Session at `position`
    /// of `pool`, open or retired while an attempt held it, means for its
    /// replacement's local addresses: through a proxy, its position, which
    /// the replacement keeps; else its addresses' blocks, blocked on the
    /// domain for the rest of the run.
    pub(super) fn blocked_on(&mut self, pool: &PoolKey, position: u64, domain_key: &str) {
        let Some(local) = self.local.as_ref() else {
            return;
        };
        let open = self
            .pools
            .get(pool)
            .and_then(|sessions| sessions.open.get(&position))
            .map(|open| open.stored.address_ordinal);
        let Some(ordinal) = open
            .or_else(|| {
                self.retiring
                    .get(&(pool.clone(), position))
                    .map(|row| row.address_ordinal)
            })
            .flatten()
        else {
            return;
        };
        if local.proxied {
            self.replaced.insert(domain_key.to_owned(), ordinal);
            return;
        }
        let Ok(addresses) = local.at(ordinal) else {
            return;
        };
        for block in blocks_of(addresses, local.blocks) {
            if self
                .blocked
                .entry(domain_key.to_owned())
                .or_default()
                .insert(block.clone())
            {
                self.changed_blocked.insert((domain_key.to_owned(), block));
            }
        }
    }
}

/// The blocks `addresses` lie in, sized by `sizes`, as run state names
/// them: the family, the prefix length and the block's number.
fn blocks_of(addresses: SessionAddresses, sizes: BlockSizes) -> Vec<String> {
    let ipv4 = addresses.ipv4.map(|address| {
        format!(
            "ipv4/{}:{}",
            sizes.ipv4,
            block_of(IpAddr::V4(address), sizes.ipv4)
        )
    });
    let ipv6 = addresses.ipv6.map(|address| {
        format!(
            "ipv6/{}:{}",
            sizes.ipv6,
            block_of(IpAddr::V6(address), sizes.ipv6)
        )
    });
    ipv4.into_iter().chain(ipv6).collect()
}
