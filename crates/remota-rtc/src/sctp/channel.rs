//! The part of the data channel that other threads touch: its state and the messages waiting for
//! the I/O thread.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;

use super::wire::{
    MAX_CHUNK_PAYLOAD, PPID_BINARY, PPID_BINARY_EMPTY, PPID_STRING, PPID_STRING_EMPTY,
};
use crate::DATACHANNEL_MAX_MESSAGE;

const MAX_QUEUED_MESSAGES: usize = 32;
const MAX_QUEUED_BYTES: usize = 524_288;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    TooLong,
    NotOpen,
    /// Too much is waiting already. Try again later.
    QueueFull,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLong => "data channel message is too long",
            Self::NotOpen => "data channel is not open",
            Self::QueueFull => "data channel send queue is full",
        })
    }
}

impl std::error::Error for SendError {}

#[derive(Default)]
struct Shared {
    established: bool,
    /// The stream that outgoing messages use, while a channel is open.
    stream_id: Option<u16>,
    queue: VecDeque<Queued>,
    queued_bytes: usize,
}

pub(super) struct Queued {
    pub stream_id: u16,
    pub ppid: u32,
    pub data: Vec<u8>,
}

/// A handle for sending from any thread. After a send, wake the I/O thread so that it calls
/// [`Association::tick`](super::Association::tick).
#[derive(Clone, Default)]
pub struct DataChannel(Arc<Mutex<Shared>>);

impl DataChannel {
    pub fn send_text(&self, text: &str) -> Result<(), SendError> {
        self.send(text.as_bytes(), PPID_STRING, PPID_STRING_EMPTY)
    }

    pub fn send_binary(&self, data: &[u8]) -> Result<(), SendError> {
        self.send(data, PPID_BINARY, PPID_BINARY_EMPTY)
    }

    pub fn is_established(&self) -> bool {
        self.0.lock().established
    }

    pub fn is_open(&self) -> bool {
        self.0.lock().stream_id.is_some()
    }

    fn send(&self, data: &[u8], ppid: u32, empty_ppid: u32) -> Result<(), SendError> {
        if data.len() > DATACHANNEL_MAX_MESSAGE {
            return Err(SendError::TooLong);
        }
        let mut shared = self.0.lock();
        let stream_id = shared.stream_id.ok_or(SendError::NotOpen)?;
        if shared.queue.len() >= MAX_QUEUED_MESSAGES
            || shared.queued_bytes + data.len() > MAX_QUEUED_BYTES
        {
            return Err(SendError::QueueFull);
        }
        shared.queued_bytes += data.len();
        shared.queue.push_back(Queued {
            stream_id,
            ppid: if data.is_empty() { empty_ppid } else { ppid },
            data: data.to_vec(),
        });
        Ok(())
    }

    /// The oldest waiting message, if it fits into `free_chunks` DATA chunks.
    pub(super) fn pop(&self, free_chunks: usize) -> Option<Queued> {
        let mut shared = self.0.lock();
        let message = shared
            .queue
            .pop_front_if(|message| chunk_count(message.data.len()) <= free_chunks)?;
        shared.queued_bytes -= message.data.len();
        Some(message)
    }

    pub(super) fn set_established(&self) {
        self.0.lock().established = true;
    }

    /// Opens the channel. While one is open, only a `preferred` one replaces its stream.
    pub(super) fn open(&self, stream_id: u16, preferred: bool) {
        let mut shared = self.0.lock();
        if shared.stream_id.is_none() || preferred {
            shared.stream_id = Some(stream_id);
        }
    }

    pub(super) fn close(&self) {
        let mut shared = self.0.lock();
        shared.established = false;
        shared.stream_id = None;
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> (bool, Option<u16>, usize, usize) {
        let shared = self.0.lock();
        (
            shared.established,
            shared.stream_id,
            shared.queue.len(),
            shared.queued_bytes,
        )
    }
}

/// How many DATA chunks a message takes. An empty one is sent as a single zero byte.
pub(super) fn chunk_count(len: usize) -> usize {
    len.max(1).div_ceil(MAX_CHUNK_PAYLOAD)
}
