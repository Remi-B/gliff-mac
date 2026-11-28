//! Linux-only encoder comparison. Compiled against the cached pinned
//! upstream sources, outside the application and fixture-tool workspaces.
use std::{env, error::Error, path::Path, time::Instant};

use gliff_proto::{
    features, ChromaMode, Codec, OutputInfo, ServerMsg, SessionInfo, VideoPipeline,
    PROTOCOL_VERSION,
};
use gliff_transport::Framed;

const FRAMES: u64 = 36;
const FPS: u32 = 30;

enum Encoder {
    Cpu(Box<gliff_sw::Encoder>),
    Gpu(gliff_vk::Encoder),
}

impl Encoder {
    fn encode(
        &mut self,
        pixels: &[u8],
        force: bool,
    ) -> Result<gliff_vk::EncodedFrame, Box<dyn Error>> {
        Ok(match self {
            Self::Gpu(encoder) => encoder.encode_bgra(pixels, force)?,
            Self::Cpu(encoder) => {
                let frame = encoder.encode_bgra(pixels, force)?;
                gliff_vk::EncodedFrame {
                    main: frame.main,
                    aux: frame.aux,
                    keyframe: frame.keyframe,
                }
            }
        })
    }
}

fn psnr(expected: &[u8], decoded: &[u8]) -> f64 {
    let squared: u64 = expected
        .chunks_exact(4)
        .zip(decoded.chunks_exact(4))
        .map(|(a, b)| {
            (0..3)
                .map(|c| i32::from(a[c]).abs_diff(i32::from(b[c])).pow(2) as u64)
                .sum::<u64>()
        })
        .sum();
    let samples = expected.len() / 4 * 3;
    10.0 * (255.0f64.powi(2) * samples as f64 / squared as f64).log10()
}

// Small high contrast strokes and the same rows translated by a few pixels per frame.
// The chroma band mixes single-pixel red/cyan with wider stripes.
fn source(width: usize, height: usize, offset: usize) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = (y + offset) % 64;
        for x in 0..width {
            let column = x % 9;
            let bgra = if y >= height * 3 / 4 {
                if (x / (1 + x * 4 / width)) % 2 == 0 {
                    [35, 30, 235, 255]
                } else {
                    [217, 188, 10, 255]
                }
            } else {
                let stroke = row % 16 < 12
                    && (column == 1
                        || (column == 6 && (x / 9) % 2 == 0)
                        || (column < 7 && row % 16 == 5));
                if stroke {
                    [238, 238, 238, 255]
                } else {
                    [30, 25, 23, 255]
                }
            };
            pixels.extend_from_slice(&bgra);
        }
    }
    pixels
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [render_node, mode, chroma, size, workload, bitrate, output] = args.as_slice() else {
        return Err(
            "expected RENDER_NODE cpu|gpu single420|dual420 WxH static|scroll BITRATE OUTPUT"
                .into(),
        );
    };
    let (width, height) = match size.as_str() {
        "1920x1080" => (1920, 1080),
        "3840x2160" => (3840, 2160),
        _ => return Err("expected 1920x1080 or 3840x2160".into()),
    };
    let dual = match chroma.as_str() {
        "dual420" => true,
        "single420" => false,
        _ => return Err("invalid chroma mode".into()),
    };
    let scroll = match workload.as_str() {
        "static" => false,
        "scroll" => true,
        _ => return Err("invalid workload".into()),
    };
    let bitrate = bitrate.parse()?;
    let chroma = if dual {
        ChromaMode::Dual420
    } else {
        ChromaMode::Single420
    };
    let (pipeline, mut encoder) = match mode.as_str() {
        "cpu" => (
            VideoPipeline::Cpu,
            Encoder::Cpu(Box::new(gliff_sw::Encoder::new(
                gliff_sw::EncoderSettings {
                    width,
                    height,
                    bitrate,
                    framerate: FPS,
                },
                dual,
            )?)),
        ),
        "gpu" => {
            let device = gliff_vk::Gpu::open(Some(Path::new(render_node)))?;
            eprintln!("encoder_api={}", device.encoder_api());
            (
                VideoPipeline::Gpu,
                Encoder::Gpu(gliff_vk::Encoder::new(
                    &device,
                    gliff_vk::EncoderSettings {
                        width,
                        height,
                        bitrate,
                        framerate: FPS,
                        vbv_ms: 500,
                    },
                    dual,
                )?),
            )
        }
        _ => return Err("invalid encoder".into()),
    };
    let name = "SYNTHETIC";
    let mut stream = Framed::new(tokio::fs::File::create(output).await?);
    stream
        .write_msg(&ServerMsg::HelloAck {
            version: PROTOCOL_VERSION,
            session: SessionInfo {
                headless: true,
                output: name.into(),
            },
            outputs: vec![OutputInfo {
                name: name.into(),
                width,
                height,
                scale_milli: 1000,
            }],
            features: features(),
        })
        .await?;
    stream
        .write_msg(&ServerMsg::StreamConfig {
            codec: Codec::H264,
            chroma,
            pipeline: Some(pipeline),
            width,
            height,
            scale_milli: 1000,
            extradata: Vec::new(),
            aux_extradata: None,
            view_width: width,
            view_height: height,
            fps_cap: FPS,
        })
        .await?;
    let mut reference = gliff_sw::Decoder::new(dual, width, height)?;
    let expected = |id| {
        source(
            width as usize,
            height as usize,
            if scroll { id as usize * 3 } else { 0 },
        )
    };
    let report = |id, picture: gliff_sw::BgraFrame| {
        assert_eq!((picture.width, picture.height), (width, height));
        let pixels = expected(id);
        let band = (height as usize * 3 / 4) * width as usize * 4;
        println!(
            "quality,{id},{:.4},{:.4}",
            psnr(&pixels[..band], &picture.pixels[..band]),
            psnr(&pixels[band..], &picture.pixels[band..])
        );
    };
    let mut next_picture = 0;
    for id in 0..FRAMES {
        let pixels = expected(id);
        let start = Instant::now();
        let frame = encoder.encode(&pixels, id == 0)?;
        let encode_us = start.elapsed().as_micros();
        let aux = frame.aux.as_deref().unwrap_or_default();
        stream
            .write_msg_with_payloads(
                &ServerMsg::VideoFrame {
                    frame_id: id,
                    pts_us: id * 1_000_000 / u64::from(FPS),
                    keyframe: frame.keyframe,
                    damage: vec![],
                    data_len: frame.main.len() as u32,
                    aux_len: aux.len() as u32,
                },
                &[&frame.main, aux],
            )
            .await?;
        println!(
            "encode,{id},{encode_us},{},{},{}",
            frame.main.len(),
            aux.len(),
            frame.keyframe
        );
        if let Some(picture) = reference.decode(&frame.main, aux)? {
            report(next_picture, picture);
            next_picture += 1;
        }
    }
    while next_picture < FRAMES {
        report(
            next_picture,
            reference.flush()?.ok_or("no delayed decoded picture")?,
        );
        next_picture += 1;
    }
    Ok(())
}
