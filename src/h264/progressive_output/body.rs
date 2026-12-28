//! Produce the optimized frame body outside the server mutex. IronRDP still
//! owns the surface, frame sequence, timestamps, flow control and DVC framing.
mod compress;

use super::super::ZgfxMessage;
use crate::progressive::Update;
use anyhow::{ensure, Result};
use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcMessage;
use ironrdp_egfx::pdu::{Codec1Type, WireToSurface1Pdu};
use ironrdp_egfx::pdu::{Codec2Type, GfxPdu, PixelFormat, WireToSurface2Pdu};
use ironrdp_graphics::clearcodec::ClearCodecEncoder;
use ironrdp_graphics::zgfx::{self, CompressionMode, Compressor};
use ironrdp_pdu::geometry::ExclusiveRectangle;

pub(super) const LARGE: usize = 48 * 1024;
pub(super) const PATCH_MIN: usize = 5 * 1024;

fn bitmap(surface: u16, data: Vec<u8>) -> GfxPdu {
    GfxPdu::WireToSurface2(WireToSurface2Pdu {
        surface_id: surface,
        codec_id: Codec2Type::RemoteFxProgressive,
        codec_context_id: surface.into(),
        pixel_format: PixelFormat::XRgb,
        bitmap_data: data,
    })
}

fn wrap(pdu: GfxPdu, compress: bool) -> Result<DvcMessage> {
    let raw = encode_vec(&pdu)?;
    // The pipeline uses CompressionMode::Never. References from an independent
    // compressor reach only into this one PDU, even after a cancelled capture.
    // Bound work on very large/photo-like frames, and never expand a segment.
    // Progressive already entropy-codes tiles. Probe at most 8 KiB so a
    // mostly incompressible redraw doesn't spend tens of ms in ZGFX. Probe
    // inside the tile data. Headers and flat title bars bias the prefix.
    let bytes = if compress
        && (LARGE..=1024 * 1024).contains(&raw.len())
        && Compressor::new()
            .compress(&raw[raw.len() / 2..raw.len() / 2 + 8192])
            .is_ok_and(|probe| probe.len() * 10 < 8192 * 9)
    {
        zgfx::compress_and_wrap_egfx(&raw, &mut Compressor::new(), CompressionMode::Auto)
            .unwrap_or_else(|_| zgfx::wrap_uncompressed(&raw))
    } else {
        zgfx::wrap_uncompressed(&raw)
    };
    Ok(Box::new(ZgfxMessage {
        bytes,
        name: "Progressive graphics command",
    }))
}

pub(super) struct Body {
    commands: Vec<DvcMessage>,
    marker: Vec<u8>,
    repairs: Vec<ironrdp_pdu::codecs::rfx::RfxRectangle>,
}

// Only compare the pixels that can still expand the horizontal bounds.
// The caller supplies the original source behind reused pixels, so a
// full repair of this rectangle also retires any resampled reference.
fn changed_rect(w: u16, h: u16, before: &[u8], after: &[u8]) -> Option<ExclusiveRectangle> {
    let stride = usize::from(w) * 4;
    if stride == 0 || before.len() != after.len() || after.len() != stride * usize::from(h) {
        return None;
    }
    let r = crate::progressive::bounds(
        stride,
        before,
        after,
        &ironrdp_pdu::codecs::rfx::RfxRectangle {
            x: 0,
            y: 0,
            width: w,
            height: h,
        },
    )?;
    Some(ExclusiveRectangle {
        left: r.x,
        top: r.y,
        right: r.x + r.width,
        bottom: r.y + r.height,
    })
}

impl Body {
    pub(super) fn prepare(surface: u16, update: Update) -> Result<Self> {
        let mut commands = Vec::with_capacity(3);
        // MS-RDPEGFX 2.2.5 permits multiple complete graphics PDUs per
        // segmented payload. Preserve scroll order and wrap only once.
        if !update.copies.is_empty() {
            let mut raw = Vec::with_capacity(28 * update.copies.len());
            for copy in update.copies {
                raw.extend_from_slice(&encode_vec(&GfxPdu::SurfaceToSurface(copy))?);
            }
            commands.push(Box::new(ZgfxMessage {
                bytes: zgfx::wrap_uncompressed(&raw),
                name: "Progressive surface copies",
            }) as DvcMessage);
        }
        if let Some(data) = update.bitmap {
            commands.push(wrap(bitmap(surface, data), true)?);
        }
        ensure!(!commands.is_empty(), "empty Progressive update");
        let marker = zgfx::wrap_uncompressed(&encode_vec(&bitmap(surface, Vec::new()))?);
        Ok(Self {
            commands,
            marker,
            repairs: update.repairs,
        })
    }

    /// Keep any surface copies, replacing only their final bitmap. Combining
    /// the independent commands in one ZGFX message lets similar text runs
    /// share compression history without referring to an earlier frame.
    pub(super) fn prefer_repairs(
        &mut self,
        surface: u16,
        (w, h): (u16, u16),
        pixels: &[u8],
        first: u8,
    ) -> usize {
        // A saved or scrolled pane can still leave a lot of glyphs to
        // send. Compare only the residual bitmap, keeping every copy.
        let has_copies = self.commands.len() > 1;
        let Some(last) = self.commands.last_mut() else {
            return 0;
        };
        let current = last.size();
        let large = has_copies && current >= LARGE;
        let limit = if large { 256 } else { 96 } * 1024;
        if !(PATCH_MIN..limit).contains(&current)
            || pixels.len() > 8_000_000
            || pixels.len() != usize::from(w) * usize::from(h) * 4
            || self.repairs.is_empty()
            || self.repairs.len() > 24
        {
            return 0;
        }
        let mut budget = if large { 512 } else { 128 } * 1024usize;
        let raw_limit = if large { 512 } else { 160 } * 1024;
        let mut encoder = ClearCodecEncoder::new();
        let mut raw = Vec::new();
        for (i, r) in self.repairs.iter().enumerate() {
            let area = usize::from(r.width) * usize::from(r.height);
            if area == 0
                || area > budget
                || r.width > 4096
                || u32::from(r.x) + u32::from(r.width) > u32::from(w)
                || u32::from(r.y) + u32::from(r.height) > u32::from(h)
            {
                return 0;
            }
            budget -= area;
            let region = crate::refine::TileRect {
                x: r.x,
                y: r.y,
                w: r.width,
                h: r.height,
            };
            let packed = crate::refine::copy_rect(pixels, usize::from(w) * 4, region);
            let mut data = encoder.encode(&packed, r.width, r.height);
            data[1] = first.wrapping_add(i as u8);
            let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id: surface,
                codec_id: Codec1Type::ClearCodec,
                pixel_format: PixelFormat::XRgb,
                destination_rectangle: ExclusiveRectangle {
                    left: r.x,
                    top: r.y,
                    right: r.x + r.width,
                    bottom: r.y + r.height,
                },
                bitmap_data: data,
            });
            let Ok(encoded) = encode_vec(&pdu) else {
                return 0;
            };
            raw.extend_from_slice(&encoded);
            if raw.len() > current * 4 || raw.len() > raw_limit {
                return 0;
            }
        }
        let Some(bytes) = compress::clear(&raw) else {
            return 0;
        };
        if bytes.len() > current * 4 / 5 {
            return 0;
        }
        *last = Box::new(ZgfxMessage {
            bytes,
            name: "ClearCodec repairs",
        });
        self.repairs.len()
    }

    /// An independent lossless redraw can compress much better on text.
    /// Only try it after the regular non-copy update has proved expensive.
    /// Keep that update intact until the alternative saves at least 20%.
    pub(super) fn prefer_clear(
        &mut self,
        surface: u16,
        (w, h): (u16, u16),
        pixels: &[u8],
        reference: &[u8],
        sequence: u8,
    ) -> bool {
        let current = self.bytes();
        if current < 96 * 1024
            || pixels.len() > 8_000_000
            || pixels.len() <= 1024 * 4
            || w > 4096
            || h > 4096
            || usize::from(w) * usize::from(h) * 4 != pixels.len()
        {
            return false;
        }
        let Some(rect) = changed_rect(w, h, reference, pixels) else {
            return false;
        };
        let stride = usize::from(w) * 4;
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        if usize::from(w) * usize::from(h) <= 1024 {
            return false;
        }
        let packed;
        let pixels = if usize::from(w) * usize::from(h) * 4 == pixels.len() {
            pixels
        } else {
            packed = crate::refine::copy_rect(
                pixels,
                stride,
                crate::refine::TileRect {
                    x: rect.left,
                    y: rect.top,
                    w,
                    h,
                },
            );
            &packed
        };
        // One BGR run costs at least four bytes. Reject dense captures
        // before allocating the encoder's segment list. Bound the size
        // accepted for multipart compression independently as well.
        let mut runs = 1;
        let mut previous = &pixels[..3];
        for p in pixels.as_chunks::<4>().0 {
            if p[..3] != *previous {
                runs += 1;
                if runs > 240_000 {
                    return false;
                }
                previous = &p[..3];
            }
        }
        let mut data = ClearCodecEncoder::new().encode(pixels, w, h);
        if data.len() > 1024 * 1024 || data.len() < 2 {
            return false;
        }
        data[1] = sequence;
        // Resampling noise can defeat run compression even on text.
        // Avoid a full ZGFX pass when a large candidate also has few
        // repeating sequences within a short sample.
        const SAMPLE: usize = 16 * 1024;
        if data.len() > current * 2 && data.len() >= 2 * SAMPLE {
            let middle = data.len() / 2;
            if !Compressor::new()
                .compress(&data[middle..middle + SAMPLE])
                .is_ok_and(|sample| sample.len() * 2 < SAMPLE)
            {
                return false;
            }
        }
        let pdu = GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: surface,
            codec_id: Codec1Type::ClearCodec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: rect,
            bitmap_data: data,
        });
        let Ok(raw) = encode_vec(&pdu) else {
            return false;
        };
        let Some(bytes) = compress::clear(&raw) else {
            return false;
        };
        if bytes.len() > current * 4 / 5 {
            return false;
        }
        self.commands = vec![Box::new(ZgfxMessage {
            bytes,
            name: "ClearCodec redraw",
        })];
        true
    }

    pub(super) fn save_first(&mut self, visible: u16, spare: u16, w: u16, h: u16) -> Result<()> {
        let save = crate::progressive::screen_copy(visible, spare, w, h);
        self.commands
            .insert(0, wrap(GfxPdu::SurfaceToSurface(save), false)?);
        Ok(())
    }

    pub(super) fn bytes(&self) -> usize {
        self.commands.iter().map(|cmd| cmd.size()).sum()
    }

    /// In the pinned IronRDP version send_remotefx_progressive_frame appends
    /// StartFrame, WireToSurface2, EndFrame. Reserve that frame with an empty
    /// bitmap, then replace *only* that exact marker before encoding DRDYNVC.
    /// No placeholder or partial batch is ever handed to the session writer.
    pub(super) fn install(self, batch: &mut Vec<DvcMessage>) -> Result<()> {
        ensure!(batch.len() >= 3, "missing Progressive graphics frame");
        let slot = batch.len() - 2;
        ensure!(
            batch[slot].size() == self.marker.len() && encode_vec(&*batch[slot])? == self.marker,
            "unexpected Progressive frame layout"
        );
        batch.splice(slot..=slot, self.commands);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_graphics::zgfx::Decompressor;
    #[test]
    fn sparse_repairs_keep_copy_order_and_wrap_after_the_last_sent_bitmap() {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        let mut pixels = [0, 0, 0, 255].repeat(512 * 256);
        let rects = vec![
            RfxRectangle {
                x: 13,
                y: 5,
                width: 276,
                height: 9,
            },
            RfxRectangle {
                x: 400,
                y: 33,
                width: 21,
                height: 8,
            },
            RfxRectangle {
                x: 128,
                y: 221,
                width: 320,
                height: 35,
            },
        ];
        for (i, p) in pixels.chunks_exact_mut(4).enumerate() {
            p[0] = (i / 512) as u8;
            p[2] = (i % 512 / 24) as u8;
        }
        let mut body = Body::prepare(
            4,
            Update {
                copies: vec![crate::progressive::screen_copy(5, 4, 512, 256)],
                bitmap: Some(vec![0; 30_000]),
                repairs: rects.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        let original = encode_vec(&*body.commands[0]).unwrap();
        let before = body.bytes();
        assert_eq!(body.prefer_repairs(4, (512, 256), &pixels, 254), 3);
        assert!(body.bytes() < before / 2);
        assert_eq!(body.commands.len(), 2);
        assert_eq!(encode_vec(&*body.commands[0]).unwrap(), original);
        let mut client = Decompressor::new();
        client.decompress(&original, &mut Vec::new()).unwrap();
        let mut raw = Vec::new();
        client
            .decompress(&encode_vec(&*body.commands[1]).unwrap(), &mut raw)
            .unwrap();
        let mut cursor = ironrdp_core::ReadCursor::new(&raw);
        let mut decoder = ironrdp_graphics::clearcodec::ClearCodecDecoder::new();
        for (i, rect) in rects.into_iter().enumerate() {
            let GfxPdu::WireToSurface1(pdu) = ironrdp_core::decode_cursor(&mut cursor).unwrap()
            else {
                panic!()
            };
            assert_eq!(pdu.surface_id, 4);
            assert_eq!(pdu.codec_id, Codec1Type::ClearCodec);
            assert_eq!(pdu.bitmap_data[1], [254, 255, 0][i]);
            let d = pdu.destination_rectangle;
            assert_eq!(
                (d.left, d.top, d.right - d.left, d.bottom - d.top),
                (rect.x, rect.y, rect.width, rect.height)
            );
            let decoded = decoder
                .decode(&pdu.bitmap_data, rect.width, rect.height)
                .unwrap();
            for (row, line) in decoded
                .chunks_exact(usize::from(rect.width) * 4)
                .enumerate()
            {
                let start = ((usize::from(rect.y) + row) * 512 + usize::from(rect.x)) * 4;
                assert_eq!(line, &pixels[start..start + line.len()]);
            }
        }
        assert!(cursor.is_empty());
    }

    #[test]
    fn large_pane_repairs_keep_the_copy_and_bound_the_extra_work() {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        let frame = [50, 66, 125, 255].repeat(1024 * 768);
        for (copy, height, expected) in [(true, 512, 8), (false, 512, 0), (true, 576, 0)] {
            let data: Vec<u8> = (0..120 * 1024)
                .scan(19u32, |state, _| {
                    *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    Some((*state >> 24) as u8)
                })
                .collect();
            let mut body = Body::prepare(
                1,
                Update {
                    copies: if copy {
                        vec![crate::progressive::screen_copy(2, 1, 1024, 768)]
                    } else {
                        Vec::new()
                    },
                    bitmap: Some(data),
                    repairs: (0..height)
                        .step_by(64)
                        .map(|y| RfxRectangle {
                            x: 0,
                            y,
                            width: 1024,
                            height: 64,
                        })
                        .collect(),
                    ..Default::default()
                },
            )
            .unwrap();
            let before = body.bytes();
            let first = encode_vec(&*body.commands[0]).unwrap();
            assert!(before > 96 * 1024);
            assert_eq!(body.prefer_repairs(1, (1024, 768), &frame, 251), expected);
            assert_eq!(encode_vec(&*body.commands[0]).unwrap(), first);
            if expected == 0 {
                assert_eq!(body.bytes(), before)
            } else {
                assert!(body.bytes() < before / 2)
            }
        }
    }

    #[test]
    fn rejected_repair_batches_preserve_every_original_command() {
        use ironrdp_pdu::codecs::rfx::RfxRectangle;
        let pixels = [1, 4, 7, 255].repeat(512 * 512);
        let rect = RfxRectangle {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        };
        for repairs in [
            vec![rect.clone(); 25],
            vec![
                rect.clone(),
                RfxRectangle {
                    x: 511,
                    ..rect.clone()
                },
            ],
            vec![RfxRectangle {
                width: 512,
                height: 512,
                ..rect.clone()
            }],
        ] {
            let mut body = Body::prepare(
                1,
                Update {
                    bitmap: Some(vec![0; 8192]),
                    repairs,
                    ..Default::default()
                },
            )
            .unwrap();
            let original = encode_vec(&*body.commands[0]).unwrap();
            assert_eq!(body.prefer_repairs(1, (512, 512), &pixels, 255), 0);
            assert_eq!(encode_vec(&*body.commands[0]).unwrap(), original);
        }
    }

    #[test]
    fn clear_non_aligned_redraw_covers_every_changed_pixel() {
        let old = [33, 44, 55, 255].repeat(181 * 139);
        let mut pixels = old.clone();
        assert!(changed_rect(181, 139, &old, &pixels).is_none());
        for (x, y) in [(73, 9), (17, 13), (168, 37), (70, 111)] {
            pixels[(y * 181 + x) * 4] = 217;
        }
        let rect = changed_rect(181, 139, &old, &pixels).unwrap();
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (17, 9, 169, 112)
        );
        let mut body = Body::prepare(
            1,
            Update {
                bitmap: Some(vec![0; 1]),
                ..Default::default()
            },
        )
        .unwrap();
        body.commands = vec![wrap(bitmap(1, vec![2; 150000]), false).unwrap()];
        assert!(body.prefer_clear(1, (181, 139), &pixels, &old, 0));
        let mut decoded = Vec::new();
        Decompressor::new()
            .decompress(&encode_vec(&*body.commands[0]).unwrap(), &mut decoded)
            .unwrap();
        let crop: Vec<_> = pixels
            .chunks_exact(181 * 4)
            .skip(9)
            .take(103)
            .flat_map(|row| row[17 * 4..169 * 4].iter().copied())
            .collect();
        let expected = GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::ClearCodec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: rect,
            bitmap_data: ClearCodecEncoder::new().encode(&crop, 152, 103),
        });
        assert_eq!(decoded, encode_vec(&expected).unwrap());
        pixels[0] = 100;
        *pixels.last_mut().unwrap() = 0;
        let r = changed_rect(181, 139, &old, &pixels).unwrap();
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 181, 139));
    }

    #[test]
    fn clear_redraw_falls_back_and_stamps_the_requested_sequence() {
        let mut body = Body::prepare(
            5,
            Update {
                bitmap: Some(vec![1; 2000]),
                ..Default::default()
            },
        )
        .unwrap();
        let frame = [32, 40, 100, 255].repeat(512 * 512);
        let old = vec![0; frame.len()];
        assert!(!body.prefer_clear(5, (512, 512), &frame, &old, 1));
        let mut client = Decompressor::new();
        let raw = [45, 123, 154, 255, 75, 125, 10, 255].repeat(512 * 256);
        for seq in [255, 0, 1] {
            let original = wrap(bitmap(5, vec![2; 150000]), false).unwrap();
            body.commands = vec![original];
            let size = body.bytes();
            assert!(!body.prefer_clear(5, (512, 512), &raw, &old, seq));
            assert_eq!(body.bytes(), size);
            assert!(body.prefer_clear(5, (512, 512), &frame, &old, seq));
            let mut decoded = Vec::new();
            client
                .decompress(&encode_vec(&*body.commands[0]).unwrap(), &mut decoded)
                .unwrap();
            let mut data = ClearCodecEncoder::new().encode(&frame, 512, 512);
            data[1] = seq;
            let expected = GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id: 5,
                codec_id: Codec1Type::ClearCodec,
                pixel_format: PixelFormat::XRgb,
                destination_rectangle: ExclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: 512,
                    bottom: 512,
                },
                bitmap_data: data,
            });
            assert_eq!(decoded, encode_vec(&expected).unwrap());
        }
    }

    #[test]
    fn large_update_matches_the_original_pdu_after_arbitrary_history() {
        let mut client = Decompressor::new();
        let mut decoded = Vec::new();
        for size in [3000, 164000, 82000] {
            let data: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
            let expected = encode_vec(&bitmap(5, data.clone())).unwrap();
            let body = Body::prepare(
                5,
                Update {
                    bitmap: Some(data),
                    ..Default::default()
                },
            )
            .unwrap();
            if size > 65536 {
                assert!(body.bytes() < size / 2);
            }
            decoded.clear();
            client
                .decompress(&encode_vec(&*body.commands[0]).unwrap(), &mut decoded)
                .unwrap();
            assert_eq!(decoded.len(), expected.len());
            assert!(decoded == expected);
        }
    }

    #[test]
    fn unexpected_envelope_cannot_send_an_empty_bitmap() {
        let body = Body::prepare(
            1,
            Update {
                bitmap: Some(vec![0; 30]),
                ..Default::default()
            },
        )
        .unwrap();
        let mut batch = vec![
            wrap(bitmap(1, vec![]), false).unwrap(),
            wrap(bitmap(2, vec![]), false).unwrap(),
            wrap(bitmap(1, vec![]), false).unwrap(),
        ];
        assert!(body.install(&mut batch).is_err());
    }
}

// Replay the 1192x788 synthetic AppKit panel, rendered offscreen or through
// ScreenCaptureKit. ARGB in memory, converted to BGRA below.
#[cfg(test)]
#[test]
#[ignore = "requires MACRDP_MOTION_FIXTURES pointing at the synthetic scroll panel"]
fn progressive_motion_replay() {
    use crate::progressive::{encode, encode_update, Motion};
    use std::time::Instant;
    let dir = std::path::PathBuf::from(std::env::var_os("MACRDP_MOTION_FIXTURES").unwrap());
    let frame = |n: usize| {
        let mut pixels = std::fs::read(dir.join(format!("frame-{n}.bgra"))).unwrap();
        assert_eq!(pixels.len(), 1192 * 788 * 4);
        for p in pixels.chunks_exact_mut(4) {
            assert_eq!(p[0], 255);
            p.reverse();
        }
        pixels
    };
    for (i, j) in [
        (24, 25),
        (24, 26),
        (24, 28),
        (24, 32),
        (24, 36),
        (25, 24),
        (24, 18),
    ] {
        let a = frame(i);
        let b = frame(j);
        let normal = encode(1192, 788, &b, Some(&a), 1).unwrap().unwrap();
        let original = wrap(bitmap(0, normal), false).unwrap().size();
        let start = Instant::now();
        let update = encode_update(1192, 788, &b, Some(&a), 1, Some(Motion::default())).unwrap();
        if (i, j) == (24, 25) {
            use ironrdp_pdu::codecs::rfx::progressive::{
                decode_progressive_stream, ProgressiveBlock, ProgressiveTile,
            };
            let blocks = decode_progressive_stream(update.bitmap.as_ref().unwrap()).unwrap();
            let ProgressiveBlock::Region(region) = &blocks[1] else {
                panic!("missing scroll region")
            };
            assert_eq!(region.quant_vals.len(), 2);
            assert!(region
                .tiles
                .iter()
                .all(|tile| matches!(tile,ProgressiveTile::Simple(t) if t.quant_idx_y==0)));
            assert!(region.tiles.iter().any(|tile|matches!(tile,ProgressiveTile::Simple(t) if t.quant_idx_cb==1 || t.quant_idx_cr==1)));
        }
        let copies = update.copies.len();
        let residual = update.bitmap.as_ref().map_or(0, Vec::len);
        let body = Body::prepare(0, update).unwrap();
        let elapsed = start.elapsed();
        let sent = body.bytes();
        println!("{i}->{j}: raw={original} copies={copies} residual={residual} wrapped={sent} elapsed={elapsed:?}");
        assert!(sent <= original);
        if j != 18 {
            assert!(sent < original / 2);
        }
    }

    // Carry the actual copy origins through a forward and reverse sequence.
    let mut previous = frame(24);
    let mut reference = None;
    let mut total = 0;
    let mut optimized = 0;
    let mut seq = 0u8;
    let mut baseline = 0;
    for (i, j) in [25, 26, 28, 32, 36, 32, 28, 26, 25, 24]
        .into_iter()
        .enumerate()
    {
        let next = frame(j);
        let normal = encode(1192, 788, &next, Some(&previous), 1)
            .unwrap()
            .unwrap();
        baseline += wrap(bitmap(0, normal), false).unwrap().size();
        let mut update = encode_update(
            1192,
            788,
            &next,
            Some(&previous),
            i as u32 + 1,
            Some(Motion {
                represented: reference.as_deref(),
                ..Default::default()
            }),
        )
        .unwrap();
        assert!(!update.copies.is_empty(), "no scroll copies on step {i}");
        reference = update.represented.take();
        if let Some(pixels) = &reference {
            assert!(pixels.iter().zip(&next).all(|(a, b)| a.abs_diff(*b) <= 12));
        }
        let mut body = Body::prepare(0, update).unwrap();
        total += body.bytes();
        let count = body.prefer_repairs(0, (1192, 788), &next, seq);
        seq = seq.wrapping_add(count as u8);
        optimized += body.bytes();
        previous = next;
    }
    println!("round trip: raw={baseline} wrapped={total}");
    println!("after repairs: {optimized}, lossless rectangles={seq}");
    assert!(optimized <= total);
    assert!(total < baseline / 2);

    let a = frame(24);
    let b = frame(18);
    let mut partial = b.clone();
    for y in 0..788 {
        let left = y * 1192 * 4..(y * 1192 + 576) * 4;
        partial[left.clone()].copy_from_slice(&a[left]);
    }
    let raw = encode(1192, 788, &partial, Some(&b), 2).unwrap().unwrap();
    let update = encode_update(
        1192,
        788,
        &partial,
        Some(&b),
        2,
        Some(Motion {
            saved: Some((1, &a)),
            ..Default::default()
        }),
    )
    .unwrap();
    assert!(update.bitmap.is_none());
    assert!(update.copies.iter().all(|c| c.source_surface_id == 1));
    let mut body = Body::prepare(0, update).unwrap();
    body.save_first(0, 2, 1192, 788).unwrap();
    println!(
        "half window: raw={} wrapped={}",
        wrap(bitmap(0, raw), false).unwrap().size(),
        body.bytes()
    );
    assert!(body.bytes() < 1024);
    for changed in [false, true] {
        let mut target = a.clone();
        if changed {
            target[0] = 91;
        }
        let update = encode_update(
            1192,
            788,
            &target,
            Some(&b),
            2,
            Some(Motion {
                saved: Some((1, &a)),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(update.copies.len(), 1);
        assert_eq!(update.copies[0].source_surface_id, 1);
        assert_eq!(update.bitmap.is_some(), changed);
        let mut body = Body::prepare(0, update).unwrap();
        body.save_first(0, 2, 1192, 788).unwrap();
        println!("switch back, overlay={changed}, wrapped={}", body.bytes());
        assert!(body.bytes() < 4096);
    }
}
