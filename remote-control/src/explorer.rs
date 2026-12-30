//! A clipboard offer is an opaque, one-use reference, never a peer-supplied source path.
use crate::clipboard::{Access, Admission, ClipboardError, ClipboardResult};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::mpsc,
    time::{timeout, Instant},
};
use uuid::Uuid;
use webrtc::data_channel::RTCDataChannel;

const LIMIT: u64 = 100 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 4096;
const CHUNK: usize = crate::protocol::CHUNK;
const REQUEST: u8 = 0;
const ENTRY: u8 = 1;
const DATA: u8 = 2;
const DONE: u8 = 3;
const FAILED: u8 = 4;
const HEADER: usize = 17;
const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
// Windows waits about 30 seconds for delayed clipboard rendering.
const RENDER_LIMIT: Duration = Duration::from_secs(27);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    parent: Option<usize>,
    name: String,
    size: Option<u64>,
}

fn require(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn check_name(name: &str) -> io::Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|tail| {
            tail.chars().count() == 1
                && tail.contains([
                    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³',
                ])
        })
    });
    require(
        !name.is_empty()
            && name.encode_utf16().count() <= 255
            && !device
            && !name.ends_with(['.', ' '])
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control),
    )
}

fn count_size(total: &mut u64, size: u64) -> io::Result<()> {
    if size > LIMIT - *total {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    *total += size;
    Ok(())
}

fn enumerate(
    roots: Vec<PathBuf>,
    current: &impl Fn() -> bool,
) -> io::Result<Vec<(PathBuf, Entry)>> {
    let mut pending: Vec<_> = roots.into_iter().map(|p| (p, None)).collect();
    require(!pending.is_empty() && pending.len() <= MAX_ENTRIES)?;
    let mut entries = Vec::new();
    let mut total = 0;
    while let Some((path, parent)) = pending.pop() {
        require(current())?;
        if parent.is_none() {
            for ancestor in path.ancestors().skip(1) {
                require(fs::symlink_metadata(ancestor)?.file_attributes() & REPARSE == 0)?;
            }
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(io::ErrorKind::InvalidData)?;
        check_name(name)?;
        let meta = fs::symlink_metadata(&path)?;
        require(meta.file_attributes() & REPARSE == 0)?;
        let size = if meta.is_dir() {
            for item in fs::read_dir(&path)? {
                require(current() && entries.len() + pending.len() + 1 < MAX_ENTRIES)?;
                pending.push((item?.path(), Some(entries.len())));
            }
            None
        } else {
            require(meta.is_file())?;
            count_size(&mut total, meta.len())?;
            Some(meta.len())
        };
        let entry = Entry {
            parent,
            name: name.to_owned(),
            size,
        };
        entries.push((path, entry));
    }
    Ok(entries)
}

/// Only a complete staging tree is ever advertised to Explorer. Cleanup never follows a tree.
pub struct Staging {
    base: PathBuf,
    paths: Vec<(PathBuf, bool)>,
    pub roots: Vec<PathBuf>,
    file: Option<(File, u64)>,
    total: u64,
}

impl Staging {
    fn new() -> io::Result<Self> {
        let base = std::env::temp_dir().join(format!("m2-paste-{}", Uuid::new_v4()));
        fs::create_dir(&base)?;
        Ok(Self {
            base,
            paths: vec![],
            roots: vec![],
            file: None,
            total: 0,
        })
    }
    fn entry(&mut self, entry: Entry) -> io::Result<()> {
        require(self.file.is_none() && self.paths.len() < MAX_ENTRIES)?;
        check_name(&entry.name)?;
        let parent = match entry.parent {
            None => &self.base,
            Some(index) => {
                &self
                    .paths
                    .get(index)
                    .filter(|(_, dir)| *dir)
                    .ok_or(io::ErrorKind::InvalidData)?
                    .0
            }
        };
        let path = parent.join(entry.name);
        require(path.as_os_str().len() <= 4096)?;
        for ancestor in parent.ancestors() {
            require(fs::symlink_metadata(ancestor)?.file_attributes() & REPARSE == 0)?;
            if ancestor == self.base {
                break;
            }
        }
        if let Some(size) = entry.size {
            count_size(&mut self.total, size)?;
            let file = File::create_new(&path)?;
            self.paths.push((path.clone(), false));
            let mut zone = path.as_os_str().to_owned();
            zone.push(":Zone.Identifier");
            fs::write(zone, b"[ZoneTransfer]\r\nZoneId=3\r\n")?;
            if size != 0 {
                self.file = Some((file, size));
            }
        } else {
            fs::create_dir(&path)?;
            self.paths.push((path.clone(), true));
        }
        if entry.parent.is_none() {
            self.roots.push(path);
        }
        Ok(())
    }
    fn frame(&mut self, kind: u8, body: &[u8]) -> io::Result<bool> {
        match kind {
            ENTRY => self.entry(serde_json::from_slice(body)?)?,
            DATA => {
                let (file, left) = self.file.as_mut().ok_or(io::ErrorKind::InvalidData)?;
                require(!body.is_empty() && body.len() as u64 <= *left)?;
                file.write_all(body)?;
                *left -= body.len() as u64;
                if *left == 0 {
                    self.file = None;
                }
            }
            DONE if body.is_empty() && !self.roots.is_empty() && self.file.is_none() => {
                return Ok(true)
            }
            FAILED if body == [1] => return Err(io::ErrorKind::FileTooLarge.into()),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(false)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        self.file = None;
        for (path, dir) in self.paths.iter().rev() {
            let result = if *dir {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            };
            if result.is_err_and(|e| e.kind() != io::ErrorKind::NotFound) {
                tracing::warn!("Could not remove a clipboard staging entry");
            }
        }
        if fs::remove_dir(&self.base).is_err() {
            tracing::warn!("Could not remove clipboard staging directory");
        }
    }
}

struct Selection {
    id: u128,
    revision: u64,
    ticket: Admission,
    paths: Vec<PathBuf>,
    sequence: fn() -> ClipboardResult<u64>,
}

#[derive(Default)]
pub struct Files {
    channel: Option<(Weak<RTCDataChannel>, Handle)>,
    selection: Option<Selection>,
    last_offer: Option<(u128, u64, Admission)>,
    incoming: Option<(u128, mpsc::Sender<Bytes>)>,
    sending: bool,
}

impl Files {
    pub fn ready(&self) -> bool {
        self.channel.is_some()
    }
    pub fn original_revision(&self, access: &Access, id: u128) -> Option<u64> {
        self.last_offer
            .as_ref()
            .filter(|(offered, _, ticket)| *offered == id && live(access, ticket))
            .map(|(_, revision, _)| *revision)
    }
    pub fn offer(
        &mut self,
        ticket: Admission,
        revision: u64,
        paths: Vec<PathBuf>,
    ) -> ClipboardResult<u128> {
        if !self.ready() {
            return Err(ClipboardError::Unavailable);
        }
        let id = Uuid::new_v4().as_u128();
        self.last_offer = Some((id, revision, ticket.clone()));
        self.selection = Some(Selection {
            id,
            revision,
            ticket,
            paths,
            sequence: crate::clipboard_windows::sequence,
        });
        Ok(id)
    }
}

fn live(access: &Access, ticket: &Admission) -> bool {
    access.is_enabled() && access.is_current(ticket)
}

async fn send(
    dc: &RTCDataChannel,
    id: u128,
    kind: u8,
    body: &[u8],
    current: &impl Fn() -> bool,
) -> io::Result<()> {
    require(body.len() <= CHUNK)?;
    let mut packet = Vec::with_capacity(HEADER + body.len());
    packet.push(kind);
    packet.extend(id.to_be_bytes());
    packet.extend_from_slice(body);
    timeout(Duration::from_secs(3), async {
        while dc.buffered_amount().await > 256 * 1024 {
            require(current())?;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        require(current())?;
        dc.send(&Bytes::from(packet))
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(())
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

fn upload(dc: &RTCDataChannel, access: &Access, selection: Selection) -> io::Result<()> {
    let deadline = Instant::now() + RENDER_LIMIT;
    let current = || {
        Instant::now() < deadline
            && live(access, &selection.ticket)
            && (selection.sequence)() == Ok(selection.revision)
    };
    let runtime = Handle::current();
    let emit = |kind, body: &[u8]| runtime.block_on(send(dc, selection.id, kind, body, &current));
    let mut buffer = [0; CHUNK];
    for (path, entry) in enumerate(selection.paths, &current)? {
        emit(ENTRY, &serde_json::to_vec(&entry)?)?;
        if let Some(mut left) = entry.size {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(OPEN_REPARSE_POINT)
                .open(path)?;
            let meta = file.metadata()?;
            require(meta.file_attributes() & REPARSE == 0 && meta.len() == left)?;
            while left > 0 {
                require(current())?;
                let n = CHUNK.min(left as usize);
                file.read_exact(&mut buffer[..n])?;
                emit(DATA, &buffer[..n])?;
                left -= n as u64;
            }
        }
    }
    emit(DONE, &[])
}

pub async fn bind(dc: &Arc<RTCDataChannel>, access: Access) {
    let channel = Arc::downgrade(dc);
    let opened = access.clone();
    dc.on_open(Box::new(move || {
        Box::pin(async move {
            opened.files().lock().unwrap().channel = Some((channel, Handle::current()));
        })
    }));
    let closed = access.clone();
    dc.on_close(Box::new(move || {
        *closed.files().lock().unwrap() = Files::default();
        Box::pin(async {})
    }));
    let weak = Arc::downgrade(dc);
    dc.on_message(Box::new(move |msg| {
        let access = access.clone();
        let weak = weak.clone();
        Box::pin(async move {
            let packet = msg.data;
            if !access.is_enabled() || !(HEADER..=HEADER + CHUNK).contains(&packet.len()) {
                return;
            }
            let id = u128::from_be_bytes(packet[1..HEADER].try_into().unwrap());
            if packet[0] == REQUEST && packet.len() == HEADER {
                let Some(dc) = weak.upgrade() else { return };
                let selection = {
                    let mut files = access.files().lock().unwrap();
                    if files.sending || !files.selection.as_ref().is_some_and(|s| s.id == id) {
                        return;
                    }
                    files.sending = true;
                    files.selection.take().unwrap()
                };
                tokio::task::spawn_blocking(move || {
                    let ticket = selection.ticket.clone();
                    if let Err(error) = upload(&dc, &access, selection) {
                        let large = error.kind() == io::ErrorKind::FileTooLarge;
                        access.report(if large {
                            "Clipboard selection exceeds 100 MiB"
                        } else {
                            "Clipboard files could not be sent"
                        });
                        let _ = Handle::current().block_on(send(
                            &dc,
                            id,
                            FAILED,
                            &[large as u8],
                            &|| live(&access, &ticket),
                        ));
                    }
                    access.files().lock().unwrap().sending = false;
                });
            } else {
                let sink = access
                    .files()
                    .lock()
                    .unwrap()
                    .incoming
                    .as_ref()
                    .filter(|(expected, _)| *expected == id)
                    .map(|(_, tx)| tx.clone());
                if let Some(tx) = sink {
                    let _ = tx.send(packet).await;
                }
            }
        })
    }));
}

/// Called only on the clipboard owner thread in response to Windows WM_RENDERFORMAT.
pub fn download(access: &Access, ticket: &Admission, id: u128) -> io::Result<Staging> {
    let (tx, mut rx) = mpsc::channel(32);
    let (dc, runtime) = {
        let mut files = access.files().lock().unwrap();
        let (weak, runtime) = files.channel.clone().ok_or(io::ErrorKind::NotConnected)?;
        let dc = weak.upgrade().ok_or(io::ErrorKind::NotConnected)?;
        require(files.incoming.is_none())?;
        files.incoming = Some((id, tx));
        (dc, runtime)
    };
    let deadline = Instant::now() + RENDER_LIMIT;
    let current = || Instant::now() < deadline && live(access, ticket);
    let result = (|| {
        require(current())?;
        let mut staging = Staging::new()?;
        // Keep Tokio timers off the Win32 window procedure: the session runtime
        // can shut down while another application is requesting the clipboard.
        let gate = access.clone();
        let admission = ticket.clone();
        let request = runtime
            .spawn(async move { send(&dc, id, REQUEST, &[], &|| live(&gate, &admission)).await });
        runtime
            .block_on(request)
            .map_err(|_| io::ErrorKind::Interrupted)??;
        loop {
            require(current())?;
            let packet = match rx.try_recv() {
                Ok(packet) => packet,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return Err(io::ErrorKind::BrokenPipe.into())
                }
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
            };
            require(current())?;
            if staging.frame(packet[0], &packet[HEADER..])? {
                return Ok(staging);
            }
        }
    })();
    access.files().lock().unwrap().incoming = None;
    result
}

#[cfg(test)]
pub async fn exercise(source: &Access, receiver: &Access) {
    for access in [source, receiver] {
        timeout(Duration::from_secs(5), async {
            while !access.files().lock().unwrap().ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Explorer channel should open");
    }
    let mut original = Staging::new().unwrap();
    let payload = vec![0x5A; CHUNK * 3 + 11];
    for (name, parent, size) in [
        ("folder", None, None),
        ("empty", Some(0), None),
        ("данные.bin", Some(0), Some(payload.len() as u64)),
        ("zero", None, Some(0)),
    ] {
        original
            .entry(Entry {
                name: name.into(),
                parent,
                size,
            })
            .unwrap();
        if size == Some(payload.len() as u64) {
            for chunk in payload.chunks(CHUNK) {
                original.frame(DATA, chunk).unwrap();
            }
        }
    }
    let ticket = source.snapshot();
    let id = {
        let mut files = source.files().lock().unwrap();
        let id = files.offer(ticket, 42, original.roots.clone()).unwrap();
        files.selection.as_mut().unwrap().sequence = || Ok(42);
        id
    };
    let access = receiver.clone();
    let received = tokio::task::spawn_blocking(move || download(&access, &access.snapshot(), id))
        .await
        .unwrap()
        .expect("loopback file paste");
    assert_eq!(received.roots.len(), 2);
    assert!(received.base.join("folder\\empty").is_dir());
    assert_eq!(
        fs::read(received.base.join("folder\\данные.bin")).unwrap(),
        payload
    );
    assert_eq!(fs::metadata(received.base.join("zero")).unwrap().len(), 0);
    let temp = received.base.clone();
    drop(received);
    assert!(!temp.exists());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_rejects_escape_devices_collisions_and_partial_trees() {
        let mut staging = Staging::new().unwrap();
        let entry = |name: &str| Entry {
            parent: None,
            name: name.into(),
            size: Some(0),
        };
        for name in [
            "..",
            "..\\outside",
            "X:\\absolute",
            "a/b",
            "nul.txt",
            "COM1",
            "file:stream",
            "trailing.",
            "",
        ] {
            assert!(staging.entry(entry(name)).is_err());
        }
        staging.entry(entry("file")).unwrap();
        assert!(staging.entry(entry("file")).is_err());
        assert!(staging
            .entry(Entry {
                parent: Some(0),
                ..entry("sub")
            })
            .is_err());
        staging
            .entry(Entry {
                size: Some(3),
                ..entry("pending")
            })
            .unwrap();
        assert!(staging.frame(DATA, b"four").is_err());
        assert!(staging.frame(DONE, &[]).is_err());
        staging.frame(DATA, b"abc").unwrap();
        assert!(staging.frame(DONE, &[]).unwrap());
    }

    #[test]
    fn explorer_checks_combined_size_before_transmitting_contents() {
        let mut stage = Staging::new().unwrap();
        for (name, size) in [("a", LIMIT - 1), ("b", 1)] {
            let path = stage.base.join(name);
            let file = File::create_new(&path).unwrap();
            stage.paths.push((path.clone(), false));
            file.set_len(size).unwrap();
            stage.roots.push(path);
        }
        assert!(enumerate(stage.roots.clone(), &|| true).is_ok());
        OpenOptions::new()
            .write(true)
            .open(&stage.roots[1])
            .unwrap()
            .set_len(2)
            .unwrap();
        assert_eq!(
            enumerate(stage.roots.clone(), &|| true)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::FileTooLarge
        );
        assert!(enumerate(stage.roots.clone(), &|| false).is_err());
        assert!(stage.frame(FAILED, &[1]).is_err());
    }
}
