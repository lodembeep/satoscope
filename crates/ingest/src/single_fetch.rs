//! Fetches single blocks, by hash, for questions the index does not answer
//! by itself (#34).

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use bitcoin::io::{self, Read, Write};
use bitcoin::p2p::{Magic, ServiceFlags};
use bitcoin::{Block, BlockHash};

use crate::block_source::{BlockAccess, BlockSource};
use crate::fetch::{FetchError, P2pBlockSource};
use crate::handshake::connect;

/// How long a peer may take for a block. A peer that does not have it can go
/// on sending other messages forever.
const BLOCK_TIME: Duration = Duration::from_secs(60);

/// Gets blocks from one peer at a time, and goes on to the next one when a
/// peer fails. The connection is kept for the next block.
///
/// A block is checked against the hash asked for, which covers its header
/// only: merkle roots are not checked.
pub struct PeerBlocks {
    peers: Vec<SocketAddr>,
    magic: Magic,
    /// The peer to connect to next.
    next: usize,
    stream: Option<TcpStream>,
}

impl PeerBlocks {
    /// Over some peers, such as those of [`crate::peers::from_dns_seeds`]. It
    /// connects to none until a block is asked for.
    #[must_use]
    pub fn new(peers: Vec<SocketAddr>, magic: Magic) -> Self {
        Self {
            peers,
            magic,
            next: 0,
            stream: None,
        }
    }

    /// Asks one peer, and keeps the connection if it answered.
    fn ask(&mut self, stream: TcpStream, hash: BlockHash) -> Result<Block, FetchError> {
        let mut limited = Limited {
            stream,
            until: Instant::now() + BLOCK_TIME,
        };
        let block = P2pBlockSource::new(&mut limited, self.magic, [hash], 1).next_block()?;
        self.stream = Some(limited.stream);

        block.ok_or(FetchError::NoPeer)
    }
}

impl BlockAccess for PeerBlocks {
    type Error = FetchError;

    /// Asks the peer it is connected to, then each peer once.
    ///
    /// # Errors
    ///
    /// Returns the error of the last peer that was asked, or
    /// [`FetchError::NoPeer`] if no connection was made.
    fn block(&mut self, hash: BlockHash) -> Result<Block, FetchError> {
        // A connection that was left alone for long is often closed.
        if let Some(stream) = self.stream.take()
            && let Ok(block) = self.ask(stream, hash)
        {
            return Ok(block);
        }

        let mut last = FetchError::NoPeer;
        for _ in 0..self.peers.len() {
            let peer = self.peers[self.next];
            self.next = (self.next + 1) % self.peers.len();
            let Ok((stream, version)) = connect(peer, self.magic) else {
                continue;
            };
            // Pruned peers do not have the old blocks.
            if !version.services.has(ServiceFlags::NETWORK) {
                continue;
            }
            match self.ask(stream, hash) {
                Ok(block) => return Ok(block),
                Err(error) => last = error,
            }
        }

        Err(last)
    }
}

/// A connection that can be read until a moment.
struct Limited {
    stream: TcpStream,
    until: Instant,
}

impl io::Read for Limited {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.until {
            return Err(io::ErrorKind::TimedOut.into());
        }

        Read::read(&mut self.stream, bytes)
    }
}

impl io::Write for Limited {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Write::write(&mut self.stream, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.stream)
    }
}
