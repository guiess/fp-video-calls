use openh264::encoder::Encoder;
use scrap::{Capturer, Display};
use std::io::ErrorKind;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::warn;

#[test]
fn geometry_changes_reject_stale_stride_and_crop_odd_edges() {
    let old = Geometry::new(4, 4).unwrap();
    let next = Geometry::new(7, 3).unwrap();
    assert_eq!((next.width, next.height), (6, 2));
    assert!(old.convert(&[0; 36]).is_err());
    assert!(next.convert(&[0; 96]).is_ok());
    assert!(next.convert(&[0; 72]).is_err());
    assert!(Geometry::new(1, 1).is_err());
}

#[test]
fn capture_reopens_after_loss_and_reports_terminal_failure() {
    let mut calls = 0;
    let result = supervise(|| {
        calls += 1;
        if calls == 1 {
            Err(Failure::Lost)
        } else {
            Err(Failure::Unavailable)
        }
    });
    assert_eq!(calls, 2);
    assert!(result.is_err());
    assert!(supervise(|| Err(Failure::Unavailable)).is_err());
    assert!(supervise(|| Err(Failure::Lost)).is_err());
}

/// A captured frame encoded as H.264 bitstream.
pub struct CapturedFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

const MAX_DIMENSION: usize = 8192;
const RECOVERY_ATTEMPTS: usize = 3;
const FRAME_INTERVAL: Duration = Duration::from_millis(1000 / 15);
const KEYFRAME_INTERVAL: usize = 30;
const FIRST_FRAME_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
enum Failure {
    Unavailable,
    Lost,
}

struct Geometry {
    source_width: usize,
    source_height: usize,
    width: usize,
    height: usize,
}

impl Geometry {
    fn new(w: usize, h: usize) -> Result<Self, Failure> {
        if !(2..=MAX_DIMENSION).contains(&w) || !(2..=MAX_DIMENSION).contains(&h) {
            return Err(Failure::Unavailable);
        }
        Ok(Self {
            source_width: w,
            source_height: h,
            width: w & !1,
            height: h & !1,
        })
    }

    fn convert(&self, bytes: &[u8]) -> Result<openh264::formats::YUVBuffer, Failure> {
        if bytes.len() % self.source_height != 0
            || bytes.len() / self.source_height < self.source_width * 4
        {
            return Err(Failure::Lost);
        }
        Ok(bgra_to_yuv_buffer(bytes, self))
    }
}

fn supervise(mut run: impl FnMut() -> Result<(), Failure>) -> Result<(), Failure> {
    for _ in 0..RECOVERY_ATTEMPTS {
        match run() {
            Err(Failure::Lost) => continue,
            result => return result,
        }
    }
    Err(Failure::Lost)
}

/// The capture thread exclusively owns the sender: terminal failure closes the session channel.
pub fn start_capture_loop(frames: mpsc::Sender<CapturedFrame>) {
    std::thread::spawn(move || {
        let mut retry = false;
        let result = supervise(|| {
            if retry {
                std::thread::sleep(Duration::from_millis(500));
            }
            retry = true;
            if frames.is_closed() {
                return Ok(());
            }
            Capture::open()?.run(&frames)
        });
        if result.is_err() {
            warn!("Screen capture unavailable");
        }
    });
}

struct Capture {
    device: Capturer,
    geometry: Geometry,
    encoder: Encoder,
    sent: usize,
}

impl Capture {
    fn open() -> Result<Self, Failure> {
        let display = Display::primary().map_err(|_| Failure::Unavailable)?;
        let device = Capturer::new(display).map_err(|_| Failure::Unavailable)?;
        let geometry = Geometry::new(device.width(), device.height())?;
        let encoder = Encoder::new().map_err(|_| Failure::Unavailable)?;
        Ok(Self {
            device,
            geometry,
            encoder,
            sent: 0,
        })
    }

    fn run(mut self, frames: &mpsc::Sender<CapturedFrame>) -> Result<(), Failure> {
        let started = Instant::now();
        while !frames.is_closed() {
            let tick = Instant::now();
            if let Some(frame) = self.next()? {
                if frames.blocking_send(frame).is_err() {
                    break;
                }
                self.sent += 1;
            } else if self.sent == 0 && started.elapsed() > FIRST_FRAME_LIMIT {
                return Err(Failure::Lost);
            }
            std::thread::sleep(FRAME_INTERVAL.saturating_sub(tick.elapsed()));
        }
        Ok(())
    }

    fn next(&mut self) -> Result<Option<CapturedFrame>, Failure> {
        let frame = match self.device.frame() {
            Ok(frame) => frame,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
            Err(_) => return Err(Failure::Lost),
        };
        let yuv = self.geometry.convert(&frame)?;
        // Bound the length of a prediction chain independently of presentation speed.
        if self.sent > 0 && self.sent % KEYFRAME_INTERVAL == 0 {
            self.encoder.force_intra_frame();
        }
        let data = self
            .encoder
            .encode(&yuv)
            .map_err(|_| Failure::Lost)?
            .to_vec();
        Ok((!data.is_empty()).then_some(CapturedFrame {
            data,
            width: self.geometry.width as u32,
            height: self.geometry.height as u32,
        }))
    }
}

/// Convert BGRA pixel data (with possible stride padding) to a packed I420 YUVBuffer.
fn bgra_to_yuv_buffer(bgra: &[u8], geometry: &Geometry) -> openh264::formats::YUVBuffer {
    let (dst_w, dst_h) = (geometry.width, geometry.height);
    let stride = bgra.len() / geometry.source_height;
    let y_size = dst_w * dst_h;
    let uv_size = (dst_w / 2) * (dst_h / 2);
    let mut yuv = vec![0u8; y_size + uv_size * 2];

    let (y_plane, uv_planes) = yuv.split_at_mut(y_size);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_size);

    for row in 0..dst_h {
        for col in 0..dst_w {
            let px = row * stride + col * 4;
            let b = bgra[px] as f32;
            let g = bgra[px + 1] as f32;
            let r = bgra[px + 2] as f32;

            y_plane[row * dst_w + col] =
                (0.299 * r + 0.587 * g + 0.114 * b).clamp(0.0, 255.0) as u8;

            if row % 2 == 0 && col % 2 == 0 {
                let uv_idx = (row / 2) * (dst_w / 2) + (col / 2);
                u_plane[uv_idx] =
                    (-0.169 * r - 0.331 * g + 0.500 * b + 128.0).clamp(0.0, 255.0) as u8;
                v_plane[uv_idx] =
                    (0.500 * r - 0.419 * g - 0.081 * b + 128.0).clamp(0.0, 255.0) as u8;
            }
        }
    }

    openh264::formats::YUVBuffer::from_vec(yuv, dst_w, dst_h)
}
