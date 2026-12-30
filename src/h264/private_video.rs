//! Explicit, connection-local native video extension. Standard AVC clients
//! never see a private codec ID. IronRDP owns framing, regions and ACKs.
use super::{WireFormat, ZgfxMessage};
use crate::videotoolbox::VideoMode;
use anyhow::{ensure, Result};
use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcMessage;
use ironrdp_egfx::pdu::{
    encode_avc420_bitmap_stream, Avc420Region, CapabilitiesAdvertisePdu, CapabilitiesV81Flags,
    CapabilitySet, Codec1Type, GfxPdu, PixelFormat, WireToSurface1Pdu,
};
use ironrdp_graphics::zgfx;
use ironrdp_pdu::geometry::ExclusiveRectangle;

pub(super) const VERSION: u32 = 0x4453_4b01;

#[derive(Default)]
pub(super) struct Selection {
    offered: VideoMode,
    selected: Option<VideoMode>,
}

impl Selection {
    pub(super) fn advertise(&mut self, caps: &CapabilitiesAdvertisePdu) {
        let mut offers = caps.0.iter().filter(|c| c.version.0 == VERSION);
        self.offered = match (offers.next(), offers.next()) {
            (Some(cap), None) => match cap.data.as_slice() {
                [id, 0, 0x43, 0x4d] => match id {
                    1 => VideoMode::High420,
                    2 => VideoMode::High444,
                    3 => VideoMode::Hevc420,
                    4 => VideoMode::Hevc444,
                    5 => VideoMode::Hevc444Fast,
                    _ => VideoMode::Baseline,
                },
                _ => VideoMode::Baseline,
            },
            _ => VideoMode::Baseline,
        };
    }

    pub(super) fn negotiate(&mut self, caps: &CapabilitySet) -> bool {
        if !matches!(caps, CapabilitySet::V8_1 { flags } if flags.contains(CapabilitiesV81Flags::AVC420_ENABLED))
        {
            self.offered = VideoMode::Baseline;
        }
        // A live encoder must not switch formats on a graphics reactivation.
        self.selected
            .is_none_or(|m| m == VideoMode::Baseline || m == self.offered)
    }

    pub(super) fn choose(
        &self,
        enabled: bool,
        bgra: bool,
        single: bool,
        wire: WireFormat,
    ) -> Result<VideoMode> {
        let eligible = enabled && bgra && single && wire == WireFormat::AnnexB;
        if let Some(selected) = self.selected {
            ensure!(
                eligible || selected == VideoMode::Baseline,
                "Incompatible private video reset"
            );
            return Ok(selected);
        }
        Ok(if eligible {
            self.offered
        } else {
            VideoMode::Baseline
        })
    }

    pub(super) fn can_fallback(&self) -> bool {
        self.selected.is_none()
    }

    pub(super) fn lock(&mut self, mode: VideoMode) {
        self.selected = Some(mode);
    }
}

// IronRDP encodes a typed WireToSurface1. Change only the codec field of
// our own freshly encoded PDU. The 8-byte GFX header and 2-byte surface ID
// precede it. Compare the entire empty reservation before replacing it.
fn command(
    surface_id: u16,
    regions: &[Avc420Region],
    payload: &[u8],
    mode: VideoMode,
) -> Result<Vec<u8>> {
    ensure!(!regions.is_empty(), "Missing video regions");
    let first = &regions[0];
    let mut dest = ExclusiveRectangle {
        left: first.left,
        top: first.top,
        right: first.right,
        bottom: first.bottom,
    };
    for r in &regions[1..] {
        dest.left = dest.left.min(r.left);
        dest.top = dest.top.min(r.top);
        dest.right = dest.right.max(r.right);
        dest.bottom = dest.bottom.max(r.bottom);
    }
    let mut raw = encode_vec(&GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: dest,
        bitmap_data: encode_avc420_bitmap_stream(regions, payload),
    }))?;
    if mode != VideoMode::Baseline {
        ensure!(
            raw.get(10..12) == Some(u16::from(Codec1Type::Avc420).to_le_bytes().as_slice()),
            "Unexpected WireToSurface1 layout"
        );
        raw[10..12].copy_from_slice(&(0xf200 | mode as u16).to_le_bytes());
    }
    Ok(zgfx::wrap_uncompressed(&raw))
}

pub(super) fn replace(
    messages: &mut [DvcMessage],
    surface: u16,
    regions: &[Avc420Region],
    payload: &[u8],
    mode: VideoMode,
) -> Result<()> {
    ensure!(
        mode != VideoMode::Baseline && !payload.is_empty(),
        "Missing private picture"
    );
    ensure!(messages.len() >= 3, "Incomplete graphics frame");
    let slot = messages.len() - 2;
    let marker = command(surface, regions, &[], VideoMode::Baseline)?;
    ensure!(
        messages[slot].size() == marker.len() && encode_vec(&*messages[slot])? == marker,
        "Private graphics reservation mismatch"
    );
    messages[slot] = Box::new(ZgfxMessage {
        bytes: command(surface, regions, payload, mode)?,
        name: "Private video command",
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_egfx::pdu::{CapabilityVersion, RawCapabilitySet};

    fn cap(id: u8) -> RawCapabilitySet {
        RawCapabilitySet::new(CapabilityVersion(VERSION), vec![id, 0, 0x43, 0x4d])
    }

    #[test]
    fn exact_offer_and_compatible_session_required() {
        let ready = CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::AVC420_ENABLED,
        };
        let mut s = Selection::default();
        let mut bad = cap(1);
        bad.data.push(0);
        for caps in [
            vec![],
            vec![bad],
            vec![cap(3), cap(3)],
            vec![cap(6)],
            vec![cap(0)],
        ] {
            s.advertise(&CapabilitiesAdvertisePdu(caps));
            assert!(s.negotiate(&ready));
            assert_eq!(
                s.choose(true, true, true, WireFormat::AnnexB).unwrap(),
                VideoMode::Baseline
            );
        }
        for id in 1..=5 {
            s.advertise(&CapabilitiesAdvertisePdu(vec![cap(id)]));
            assert!(s.negotiate(&ready));
            assert_eq!(
                s.choose(true, true, true, WireFormat::AnnexB).unwrap() as u8,
                id
            );
        }
        for (enable, bgra, single, wire) in [
            (false, true, true, WireFormat::AnnexB),
            (true, false, true, WireFormat::AnnexB),
            (true, true, false, WireFormat::AnnexB),
            (true, true, true, WireFormat::LengthPrefixed),
        ] {
            assert_eq!(
                s.choose(enable, bgra, single, wire).unwrap(),
                VideoMode::Baseline
            );
        }
        s.lock(VideoMode::Hevc444Fast);
        assert!(!s.can_fallback());
        assert!(s.choose(true, false, true, WireFormat::AnnexB).is_err());
        s.advertise(&CapabilitiesAdvertisePdu(vec![cap(1)]));
        assert!(!s.negotiate(&ready));
    }

    #[test]
    fn private_codec_changes_only_the_id_and_preserves_both_masks() {
        let mut regions = [
            super::super::frame_region(32, 64),
            super::super::frame_region(90, 92),
        ];
        regions[1].left = 80;
        let packet = [0, 0, 0, 1, 0x65, 0x42];
        let marker = command(7, &regions, &[], VideoMode::Baseline).unwrap();
        let mut batch: Vec<DvcMessage> = [vec![1], marker, vec![2]]
            .into_iter()
            .map(|bytes| {
                Box::new(ZgfxMessage {
                    bytes,
                    name: "test",
                }) as DvcMessage
            })
            .collect();
        assert!(replace(&mut batch, 8, &regions, &packet, VideoMode::High444).is_err());
        replace(&mut batch, 7, &regions, &packet, VideoMode::High444).unwrap();
        let private = encode_vec(&*batch[1]).unwrap();
        let public = command(7, &regions, &packet, VideoMode::Baseline).unwrap();
        let mut expected = public;
        assert_eq!(
            &expected[12..14],
            &u16::from(Codec1Type::Avc420).to_le_bytes()
        );
        expected[12..14].copy_from_slice(&0xf202u16.to_le_bytes());
        assert_eq!(private, expected);
        assert!(replace(&mut batch, 7, &regions, &packet, VideoMode::High444).is_err());
    }
}
