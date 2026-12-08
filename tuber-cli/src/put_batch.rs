//! `put-batch`: bodies from the arguments or stdin's lines, sent in batches
//! within the server's limits, stopping at the first job tuber refuses.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Stdin};
use tuber_lib::{BatchJob, Error, PutBatchLimits, PutResult, TuberClient};

/// stdin's read buffer, so a piped file fills batches rather than sending
/// one per 8 KiB read.
const STDIN_BUF: usize = 1 << 20;

/// Where the bodies come from: the arguments, or stdin, a line each.
pub enum Bodies {
    Args(std::iter::Enumerate<std::vec::IntoIter<OsString>>),
    Stdin { reader: BufReader<Stdin>, line: usize },
}

impl Bodies {
    pub fn args(args: Vec<OsString>) -> Self {
        Self::Args(args.into_iter().enumerate())
    }

    pub fn stdin() -> Self {
        Self::Stdin { reader: BufReader::with_capacity(STDIN_BUF, io::stdin()), line: 0 }
    }

    /// The next body, with where it came from counting from 1: its argument,
    /// or its line of stdin. Empty lines are skipped, but counted, so the
    /// number is the line's in the file. An empty argument is an empty body.
    fn next(&mut self) -> io::Result<Option<(usize, Vec<u8>)>> {
        match self {
            // On Unix these are the argument's own bytes.
            Self::Args(args) => Ok(args.next().map(|(i, arg)| (i + 1, arg.into_encoded_bytes()))),
            Self::Stdin { reader, line } => loop {
                let mut body = Vec::new();
                if reader.read_until(b'\n', &mut body)? == 0 {
                    return Ok(None);
                }
                *line += 1;
                if body.ends_with(b"\n") {
                    body.pop();
                    if body.ends_with(b"\r") {
                        body.pop();
                    }
                }
                if !body.is_empty() {
                    return Ok(Some((*line, body)));
                }
            },
        }
    }

    /// Whether another body can be had without waiting for one to be written.
    fn ready(&self) -> bool {
        match self {
            Self::Args(_) => true,
            Self::Stdin { reader, .. } => reader.buffer().contains(&b'\n'),
        }
    }
}

/// What every job of the run is put with.
pub struct Fields<'a> {
    pub priority: u32,
    pub delay: u32,
    pub ttr: u32,
    pub tags: &'a [String],
}

impl Fields<'_> {
    fn job<'b>(&'b self, body: &'b [u8]) -> BatchJob<'b> {
        BatchJob { priority: self.priority, delay: self.delay, ttr: self.ttr, body, tags: self.tags }
    }
}

/// How a run went. The jobs in `put` went in, in order; the rest didn't.
#[derive(Default)]
pub struct Ran {
    pub put: Vec<PutResult>,
    /// Where tuber refused, and its reply: nothing from that body on was
    /// put.
    pub refused: Option<(usize, Error)>,
    /// The run broke off for another reason: the connection, or stdin.
    /// Whether the batch in flight went in isn't known.
    pub failed: Option<anyhow::Error>,
}

/// Put `bodies` with `put-batch`. A batch is the bodies at hand when its
/// first arrives, up to the server's limits, so a file piped in goes in
/// full batches while lines written slowly go as they come.
pub async fn run(
    client: &mut TuberClient,
    bodies: &mut Bodies,
    limits: PutBatchLimits,
    fields: &Fields<'_>,
) -> Ran {
    let mut ran = Ran::default();
    // A body read that didn't fit the last batch: the next one's first.
    let mut held = None;
    loop {
        let mut batch: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut frame = 0;
        let mut too_big = None;
        loop {
            let next = match held.take() {
                Some(body) => Some(body),
                // Wait for a batch's first body, but not for more.
                None if !batch.is_empty() && !bodies.ready() => break,
                None => match bodies.next() {
                    Ok(body) => body,
                    Err(e) => {
                        ran.failed = Some(anyhow::Error::new(e).context("reading stdin"));
                        break;
                    }
                },
            };
            let Some((at, body)) = next else { break };
            // tuber would refuse its whole batch, without saying which job
            // was too big, so it stops the run here, unsent.
            if body.len() > limits.body_bytes {
                too_big = Some(at);
                break;
            }
            let bytes = fields.job(&body).frame_len();
            if !batch.is_empty() && (batch.len() == limits.jobs || frame + bytes > limits.frame_bytes) {
                held = Some((at, body));
                break;
            }
            frame += bytes;
            batch.push((at, body));
        }

        if !batch.is_empty() {
            let jobs: Vec<_> = batch.iter().map(|(_, body)| fields.job(body)).collect();
            match client.put_batch(&jobs).await {
                Ok(done) => {
                    let n = done.put.len();
                    ran.put.extend(done.put);
                    if let Some(err) = done.refused {
                        ran.refused = Some((batch[n].0, err));
                        return ran;
                    }
                }
                // Refused whole: nothing in it was put.
                Err(err) if err.reply().is_some() => {
                    ran.refused = Some((batch[0].0, err));
                    return ran;
                }
                Err(err) => {
                    ran.failed = Some(err.into());
                    return ran;
                }
            }
        }
        if let Some(at) = too_big {
            ran.refused = Some((at, Error::JobTooBig));
            return ran;
        }
        // Out of bodies, or stdin failed once what it gave was put.
        if ran.failed.is_some() || (batch.is_empty() && held.is_none()) {
            return ran;
        }
    }
}
