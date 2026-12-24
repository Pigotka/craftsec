//! HEVC decoding through the GPU's D3D11 video decoder. Works on NVIDIA, AMD
//! and Intel, and leaves the picture in video memory.

use crate::gfx::Gpu;
use crate::hevc::*;
use anyhow::{bail, ensure, Context, Result};
use std::collections::HashMap;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

const E_PENDING: windows::core::HRESULT = windows::core::HRESULT(0x8000000Au32 as i32);
const SURFACES: usize = 10;
const PROFILE: windows::core::GUID = D3D11_DECODER_PROFILE_HEVC_VLD_MAIN;

struct Hw {
    sps: Sps,
    dec: ID3D11VideoDecoder,
    tex: ID3D11Texture2D,
    views: Vec<ID3D11VideoDecoderOutputView>,
}

pub struct Decoder {
    gpu: Gpu,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    spss: HashMap<u32, Sps>,
    ppss: HashMap<u32, Pps>,
    hw: Option<Hw>,
    /// (surface, POC) of pictures kept as references.
    dpb: Vec<(usize, i32)>,
    prev_poc: i32,
    shown: Option<usize>,
    report: u32,
    /// Goes up whenever the surfaces are created anew.
    pub generation: u32,
}

impl Decoder {
    pub fn new(gpu: &Gpu) -> Result<Decoder> {
        let vdev: ID3D11VideoDevice = gpu.dev.cast().context("GPU without video support")?;
        let ok = unsafe { vdev.CheckVideoDecoderFormat(&PROFILE, DXGI_FORMAT_NV12) };
        ensure!(ok.is_ok_and(|b| b.as_bool()), "this GPU cannot decode HEVC");
        Ok(Decoder {
            gpu: gpu.clone(),
            vctx: gpu.ctx.cast()?,
            vdev,
            spss: HashMap::new(),
            ppss: HashMap::new(),
            hw: None,
            dpb: vec![],
            prev_poc: 0,
            shown: None,
            report: 0,
            generation: 0,
        })
    }

    pub fn texture(&self) -> Option<&ID3D11Texture2D> {
        self.hw.as_ref().map(|h| &h.tex)
    }

    /// Visible picture area.
    pub fn picture(&self) -> Option<RECT> {
        self.hw.as_ref().map(|h| RECT { left: 0, top: 0, right: h.sps.crop_w as i32, bottom: h.sps.crop_h as i32 })
    }

    fn open_hw(&mut self, sps: &Sps) -> Result<()> {
        if self.hw.as_ref().is_some_and(|h| h.sps == *sps) {
            return Ok(());
        }
        self.hw = None;
        self.dpb.clear();
        self.shown = None;
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: PROFILE,
            SampleWidth: sps.width,
            SampleHeight: sps.height,
            OutputFormat: DXGI_FORMAT_NV12,
        };
        let cfg = unsafe {
            let n = self.vdev.GetVideoDecoderConfigCount(&desc)?;
            let mut found = None;
            for i in 0..n {
                let mut c = D3D11_VIDEO_DECODER_CONFIG::default();
                self.vdev.GetVideoDecoderConfig(&desc, i, &mut c)?;
                if c.ConfigBitstreamRaw == 1 {
                    found = Some(c);
                    break;
                }
            }
            found.with_context(|| format!("GPU cannot decode HEVC at {}x{}", sps.width, sps.height))?
        };
        let align = |v: u32| (v + 127) & !127;
        let tex = self.gpu.texture(
            align(sps.width), align(sps.height), DXGI_FORMAT_NV12, SURFACES as u32, D3D11_BIND_DECODER, false,
        )?;
        let dec = unsafe { self.vdev.CreateVideoDecoder(&desc, &cfg)? };
        let mut views = vec![];
        for i in 0..SURFACES as u32 {
            let d = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                DecodeProfile: PROFILE,
                ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VDOV { ArraySlice: i },
                },
            };
            let mut v = None;
            unsafe { self.vdev.CreateVideoDecoderOutputView(&tex, &d, Some(&mut v))? };
            views.push(v.unwrap());
        }
        self.hw = Some(Hw { sps: sps.clone(), dec, tex, views });
        self.generation += 1;
        Ok(())
    }

    /// Decodes one picture; returns the surface index holding it.
    pub fn decode(&mut self, au: &[u8]) -> Result<usize> {
        let mut slices = vec![];
        for n in nals(au) {
            match nal_type(n) {
                33 => {
                    let s = parse_sps(n)?;
                    self.spss.insert(s.id, s);
                }
                34 => {
                    let p = parse_pps(n)?;
                    self.ppss.insert(p.id, p);
                }
                0..=31 => slices.push(n),
                _ => {}
            }
        }
        ensure!(slices.first().is_some_and(|s| first_in_picture(s)), "frame without a first slice");
        let find = |id: u32| {
            let p = self.ppss.get(&id)?;
            Some((self.spss.get(&p.sps)?.clone(), p.clone()))
        };
        let sl = parse_slice(slices[0], find)?;
        let (sps, pps) = find(sl.pps).unwrap();
        self.open_hw(&sps)?;

        // Picture order count (spec 8.3.1).
        let poc = if sl.idr {
            0
        } else {
            let max = 1i32 << sps.log2_poc_lsb;
            let (lsb, prev_lsb) = (sl.poc_lsb as i32, self.prev_poc & (max - 1));
            let msb = self.prev_poc - prev_lsb;
            lsb + if lsb < prev_lsb && prev_lsb - lsb >= max / 2 {
                msb + max
            } else if lsb > prev_lsb && lsb - prev_lsb > max / 2 {
                msb - max
            } else {
                msb
            }
        };
        self.prev_poc = poc;

        // Reference picture set (spec 8.3.2): anything not listed is dropped.
        let keep: Vec<i32> = sl.rps.neg.iter().chain(&sl.rps.pos).map(|r| poc + r.0).collect();
        self.dpb.retain(|(_, p)| keep.contains(p));
        let mut before = vec![];
        let mut after = vec![];
        for (list, out) in [(&sl.rps.neg, &mut before), (&sl.rps.pos, &mut after)] {
            for (d, _) in list.iter().filter(|r| r.1) {
                let i = self.dpb.iter().position(|(_, p)| *p == poc + d);
                out.push(i.with_context(|| format!("missing reference picture {}", poc + d))? as u8);
            }
        }
        ensure!(before.len() <= 8 && after.len() <= 8 && self.dpb.len() <= 15, "too many references");
        let cur = (0..SURFACES)
            .find(|i| Some(*i) != self.shown && !self.dpb.iter().any(|(s, _)| s == i))
            .context("no free surface")?;

        self.report = self.report.wrapping_add(1).max(1);
        let pic = pic_params(&sps, &pps, &sl, cur, poc, &self.dpb, &before, &after, self.report);
        self.run(cur, &pic, &slices)?;
        self.dpb.push((cur, poc));
        self.shown = Some(cur);
        Ok(cur)
    }

    fn run(&self, cur: usize, pic: &[u8], slices: &[&[u8]]) -> Result<()> {
        let hw = self.hw.as_ref().unwrap();
        unsafe {
            let mut tries = 0;
            while let Err(e) = self.vctx.DecoderBeginFrame(&hw.dec, &hw.views[cur], 0, None) {
                tries += 1;
                if e.code() != E_PENDING || tries > 100 {
                    return Err(e).context("DecoderBeginFrame");
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let r = self.fill(hw, pic, slices);
            self.vctx.DecoderEndFrame(&hw.dec)?;
            r
        }
    }

    unsafe fn fill(&self, hw: &Hw, pic: &[u8], slices: &[&[u8]]) -> Result<()> {
        let total: usize = slices.iter().map(|s| s.len() + 3).sum();
        let (bits, room) = self.map(hw, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM)?;
        if room < total {
            let _ = self.vctx.ReleaseDecoderBuffer(&hw.dec, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM);
            bail!("frame of {total} bytes does not fit the decoder's {room}-byte buffer");
        }
        let mut ctl: Vec<u8> = vec![];
        let mut at = 0;
        for (i, s) in slices.iter().enumerate() {
            let mut len = s.len() + 3;
            bits.add(at).copy_from_nonoverlapping([0u8, 0, 1].as_ptr(), 3);
            bits.add(at + 3).copy_from_nonoverlapping(s.as_ptr(), s.len());
            if i + 1 == slices.len() {
                // The hardware wants the data padded to 128 bytes.
                let pad = ((at + len).next_multiple_of(128) - at - len).min(room - at - len);
                bits.add(at + len).write_bytes(0, pad);
                len += pad;
            }
            // DXVA_Slice_HEVC_Short: packed u32, u32, u16.
            ctl.extend((at as u32).to_le_bytes());
            ctl.extend((len as u32).to_le_bytes());
            ctl.extend([0, 0]);
            at += len;
        }
        self.vctx.ReleaseDecoderBuffer(&hw.dec, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM)?;
        self.put(hw, D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, pic)?;
        self.put(hw, D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, &ctl)?;
        let d = |t, n: usize| D3D11_VIDEO_DECODER_BUFFER_DESC { BufferType: t, DataSize: n as u32, ..Default::default() };
        self.vctx
            .SubmitDecoderBuffers(
                &hw.dec,
                &[
                    d(D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, pic.len()),
                    d(D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, at),
                    d(D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, ctl.len()),
                ],
            )
            .context("SubmitDecoderBuffers")
    }

    unsafe fn map(&self, hw: &Hw, t: D3D11_VIDEO_DECODER_BUFFER_TYPE) -> Result<(*mut u8, usize)> {
        let (mut n, mut p) = (0u32, std::ptr::null_mut());
        self.vctx.GetDecoderBuffer(&hw.dec, t, &mut n, &mut p)?;
        Ok((p as *mut u8, n as usize))
    }

    unsafe fn put(&self, hw: &Hw, t: D3D11_VIDEO_DECODER_BUFFER_TYPE, d: &[u8]) -> Result<()> {
        let (p, room) = self.map(hw, t)?;
        p.copy_from_nonoverlapping(d.as_ptr(), d.len().min(room));
        self.vctx.ReleaseDecoderBuffer(&hw.dec, t)?;
        ensure!(room >= d.len(), "decoder buffer too small");
        Ok(())
    }
}

/// Lays out DXVA_PicParams_HEVC (232 bytes, see dxva.h) by hand.
#[allow(clippy::too_many_arguments)]
fn pic_params(
    s: &Sps, p: &Pps, sl: &Slice, cur: usize, poc: i32, dpb: &[(usize, i32)], before: &[u8], after: &[u8], report: u32,
) -> Vec<u8> {
    let mut o = Vec::with_capacity(232);
    let cb = s.log2_min_cb_m3 + 3;
    let f = |b: bool, n: u32| (b as u32) << n;
    o.extend(((s.width >> cb) as u16).to_le_bytes());
    o.extend(((s.height >> cb) as u16).to_le_bytes());
    o.extend(((s.chroma | (s.log2_poc_lsb - 4) << 9) as u16).to_le_bytes());
    o.push(cur as u8);
    for v in [
        s.max_dec_minus1, s.log2_min_cb_m3, s.log2_diff_cb, s.log2_min_tb_m2, s.log2_diff_tb, s.depth_inter,
        s.depth_intra, s.rps.len() as u32, s.num_lt_sps, p.l0_m1, p.l1_m1,
    ] {
        o.push(v as u8);
    }
    o.push(p.init_qp as i8 as u8);
    o.push(sl.rps_ref_deltas);
    o.extend(sl.rps_bits.to_le_bytes());
    o.extend([0, 0]);
    let mut tools = f(s.amp, 1) | f(s.sao, 2) | f(s.pcm, 3);
    if s.pcm {
        tools |= s.pcm_luma_m1 << 4 | s.pcm_chroma_m1 << 8 | s.pcm_log2_min_m3 << 12
            | s.pcm_log2_diff << 14 | f(s.pcm_no_filter, 16);
    }
    tools |= f(s.long_term, 17) | f(s.temporal_mvp, 18) | f(s.strong_intra, 19) | f(p.dependent_slices, 20)
        | f(p.output_flag, 21) | p.extra_bits << 22 | f(p.sign_hiding, 25) | f(p.cabac_init, 26);
    o.extend(tools.to_le_bytes());
    let props = f(p.constrained_intra, 0) | f(p.transform_skip, 1) | f(p.cu_qp_delta, 2)
        | f(p.slice_chroma_off, 3) | f(p.weighted, 4) | f(p.weighted_bi, 5) | f(p.bypass, 6) | f(p.wpp, 8)
        | f(p.filter_slices, 11) | f(p.db_override, 12) | f(p.db_off, 13) | f(p.lists_mod, 14)
        | f(p.hdr_ext, 15) | f(sl.irap, 16) | f(sl.idr, 17) | f(sl.intra, 18);
    o.extend(props.to_le_bytes());
    o.extend([p.cb_off as i8 as u8, p.cr_off as i8 as u8, 0, 0]);
    o.extend([0; (19 + 21) * 2]);
    o.extend([p.cu_qp_depth as u8, p.beta as i8 as u8, p.tc as i8 as u8, p.merge_m2 as u8]);
    o.extend(poc.to_le_bytes());
    (0..15).for_each(|i| o.push(dpb.get(i).map_or(0xFF, |r| r.0 as u8)));
    o.push(0);
    (0..15).for_each(|i| o.extend(dpb.get(i).map_or(0, |r| r.1).to_le_bytes()));
    for l in [before, after, &[]] {
        (0..8).for_each(|i| o.push(*l.get(i).unwrap_or(&0xFF)));
    }
    o.extend([0; 4]);
    o.extend(report.to_le_bytes());
    debug_assert_eq!(o.len(), 232);
    o
}
