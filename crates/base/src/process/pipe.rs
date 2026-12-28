use super::POLL;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use std::io::{ErrorKind, Read, Result};
use std::os::fd::AsFd;
use std::sync::{mpsc, Arc, Weak};

const CHUNK: usize = 64 * 1024;

pub(super) struct Pipe {
    pub(super) read: mpsc::Receiver<Result<Vec<u8>>>,
    _wanted: Arc<()>,
}

impl Pipe {
    pub(super) fn drain<R: Read + AsFd + Send + 'static>(pipe: Option<R>) -> Self {
        let (tx, read) = mpsc::channel();
        let wanted = Arc::new(());
        let reader = Arc::downgrade(&wanted);
        std::thread::spawn(move || drop(tx.send(read_while(&reader, pipe))));
        Self { read, _wanted: wanted }
    }
}

pub(super) fn read_while<R: Read + AsFd>(wanted: &Weak<()>, pipe: Option<R>) -> Result<Vec<u8>> {
    let mut all = Vec::new();
    let Some(mut pipe) = pipe else {
        return Ok(all);
    };
    let mut chunk = vec![0; CHUNK];
    while wanted.strong_count() > 0 {
        if !readable(&pipe)? {
            continue;
        }
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => all.extend(chunk.iter().take(n)),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(all)
}

fn readable(pipe: &impl AsFd) -> Result<bool> {
    let limit = Timespec::try_from(POLL).map_err(std::io::Error::other)?;
    match poll(&mut [PollFd::new(pipe, PollFlags::IN)], Some(&limit)) {
        Err(Errno::INTR) => Ok(false),
        ready => Ok(ready? > 0),
    }
}
