use openh264::{decoder::Decoder, formats::YUVSource};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

const MAX_DIMENSION: usize = 8192;
const FRAME_HEADER: usize = 8;

/// A presentation snapshot has no dependency on earlier frames.
pub struct Snapshot {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

/// One slot per session. A paused UI resumes on the last complete picture.
#[derive(Clone, Default)]
pub struct LatestFrame(Arc<Mutex<Option<Snapshot>>>);

impl LatestFrame {
    pub fn take(&self) -> Option<Snapshot> {
        self.0.lock().ok()?.take()
    }

    fn publish(&self, frame: Snapshot) -> Result<(), &'static str> {
        let previous = self
            .0
            .lock()
            .map_err(|_| "Display unavailable")?
            .replace(frame);
        drop(previous);
        Ok(())
    }
}

fn dimensions(header: &[u8]) -> Result<[usize; 2], &'static str> {
    let width = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    let height = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    let size = [width, height];
    if !size
        .iter()
        .all(|n| (2..=MAX_DIMENSION).contains(n) && n % 2 == 0)
    {
        return Err("Invalid screen dimensions");
    }
    Ok(size)
}

fn decode(decoder: &mut Decoder, packet: &[u8]) -> Result<Option<Snapshot>, &'static str> {
    let (header, encoded) = packet
        .split_at_checked(FRAME_HEADER)
        .ok_or("Short screen frame")?;
    let size = dimensions(header)?;
    let Some(frame) = decoder
        .decode(encoded)
        .map_err(|_| "Invalid screen frame")?
    else {
        return Ok(None);
    };
    let (width, height) = frame.dimensions();
    if size != [width, height] {
        return Err("Screen dimensions changed unexpectedly");
    }
    let mut rgba = vec![0; width * height * 4];
    frame.write_rgba8(&mut rgba);
    Ok(Some(Snapshot { size, rgba }))
}

/// Decode in wire order on a blocking worker. Only decoded snapshots may be replaced.
pub fn decode_stream(
    mut encoded: mpsc::Receiver<Vec<u8>>,
    latest: LatestFrame,
) -> Result<usize, &'static str> {
    let mut decoder = Decoder::new().map_err(|_| "Screen decoder unavailable")?;
    let mut count = 0;
    while let Some(packet) = encoded.blocking_recv() {
        if let Some(frame) = decode(&mut decoder, &packet)? {
            latest.publish(frame)?;
            count += 1;
        }
    }
    Ok(count)
}
