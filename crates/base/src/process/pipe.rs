use super::POLL;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use std::io::{BufRead, BufReader, ErrorKind, Read, Result, Write};
use std::os::fd::AsFd;
use std::sync::{mpsc, Arc, Weak};

const CHUNK: usize = 64 * 1024;

pub(super) struct Pipe {
    pub(super) read: mpsc::Receiver<Result<Vec<u8>>>,
    _wanted: Arc<()>,
}

impl Pipe {
    pub(super) fn drain<R: Read + AsFd + Send + 'static>(pipe: Option<R>, keep: Option<usize>) -> Self {
        let (tx, read) = mpsc::channel();
        let wanted = Arc::new(());
        let reader = Arc::downgrade(&wanted);
        std::thread::spawn(move || drop(tx.send(read_while(&reader, pipe, keep))));
        Self { read, _wanted: wanted }
    }
}

pub(super) fn pass_on<R: Read + Send + 'static>(
    from: Option<R>,
    mut to: impl Write + Send + 'static,
    (find, show): (&str, &str),
) -> mpsc::Receiver<Result<()>> {
    let (find, show) = (find.to_owned(), show.to_owned());
    let (tx, done) = mpsc::channel();
    let all = move || -> Result<()> {
        let Some(from) = from else { return Ok(()) };
        let (mut from, mut line) = (BufReader::new(from), Vec::new());
        while from.read_until(b'\n', &mut line)? > 0 {
            match std::str::from_utf8(&line) {
                Ok(text) => to.write_all(text.replace(&find, &show).as_bytes())?,
                Err(_) => to.write_all(&line)?,
            }
            to.flush()?;
            line.clear();
        }
        Ok(())
    };
    std::thread::spawn(move || drop(tx.send(all())));
    done
}

pub(super) fn read_while<R: Read + AsFd>(wanted: &Weak<()>, pipe: Option<R>, keep: Option<usize>) -> Result<Vec<u8>> {
    let (mut all, mut mid_line) = (Vec::new(), false);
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
            Ok(n) => {
                all.extend(chunk.iter().take(n));
                let over = keep.map_or(0, |keep| all.len().saturating_sub(keep));
                if let Some(last) = all.drain(..over).next_back() {
                    mid_line = last != b'\n';
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if mid_line {
        let partial = all
            .iter()
            .position(|b| *b == b'\n')
            .map_or(all.len(), |end| end.saturating_add(1));
        all.drain(..partial);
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
