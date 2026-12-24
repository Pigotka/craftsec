//! Full colour resolution on top of ordinary video.
//!
//! Video carries colour at half the width and height (4:2:0), which smears
//! coloured text. Few graphics cards decode anything better, so we do as Remote
//! Desktop does: a second picture carries what is missing. For each block of
//! 2x2 pixels the video has the average colour, and the detail picture has the
//! three differences (left/right, top/bottom, diagonal) for both colour values.
//! Those six numbers per block are exactly what a 4:2:0 picture has room for.
//!
//! Details are sent when the image rests, not with every frame. The client uses
//! them only where the video still looks as it did back then.

use crate::gfx::Gpu;
use anyhow::{anyhow, Context, Result};
use windows::core::{s, PCSTR};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const SHADERS: &str = r#"
float4 whole(uint i : SV_VertexID) : SV_Position {
    return float4(i == 1 ? 3 : -1, i == 2 ? -3 : 1, 0, 1);
}

// ---- host: from the screen (BGRA) to video and details. BT.709, 16-235.
Texture2D<float4> screen : register(t0);

float luma(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }
float2 colour(int2 p) {
    float3 c = screen.Load(int3(p, 0)).rgb;
    return (c.br - luma(c)) / float2(1.8556, 1.5748);
}
float video_y(float4 at : SV_Position) : SV_Target {
    return (16 + 219 * luma(screen.Load(int3(at.xy, 0)).rgb)) / 255;
}
float2 mix4(int2 block, float3 signs) {
    int2 p = block * 2;
    return (colour(p) + colour(p + int2(1, 0)) * signs.x + colour(p + int2(0, 1)) * signs.y
        + colour(p + int2(1, 1)) * signs.z) / 4;
}
float2 pack2(float2 c) { return (128 + 224 * c) / 255; }
float2 video_c(float4 at : SV_Position) : SV_Target { return pack2(mix4(at.xy, float3(1, 1, 1))); }

// Quarters of the brightness plane: left/right above top/bottom, blue beside red.
float detail_y(float4 at : SV_Position) : SV_Target {
    uint2 size; screen.GetDimensions(size.x, size.y);
    int2 p = at.xy, half_size = size / 2, part = p >= half_size;
    float2 c = pack2(mix4(p - part * half_size, part.y ? float3(1, -1, -1) : float3(-1, 1, -1)));
    return part.x ? c.y : c.x;
}
float2 detail_c(float4 at : SV_Position) : SV_Target { return pack2(mix4(at.xy, float3(-1, -1, 1))); }

// ---- client: the video now, the video when the details were made, the details
Texture2D<float> now_y : register(t0);
Texture2D<float2> now_c : register(t1);
Texture2D<float> then_y : register(t2);
Texture2D<float2> then_c : register(t3);
Texture2D<float> more_y : register(t4);
Texture2D<float2> more_c : register(t5);
cbuffer Info : register(b0) { int2 size; int2 origin; float use; float3 unused; }

float2 near_c(int2 b) { return now_c.Load(int3(clamp(b, 0, size / 2 - 1), 0)); }

float4 join(float4 at : SV_Position) : SV_Target {
    int2 p = int2(at.xy) - origin, b = p / 2, half_size = size / 2;
    float2 side = (p & 1) ? -1 : 1;
    float y = now_y.Load(int3(p, 0));
    float2 c = near_c(b);
    // Without details: blend with the neighbours.
    int2 n = -int2(side);
    float2 soft = (9 * c + 3 * near_c(b + int2(n.x, 0)) + 3 * near_c(b + int2(0, n.y)) + near_c(b + n)) / 16;
    if (use > 0) {
        float2 dc = abs(c - then_c.Load(int3(b, 0)));
        float changed = max(dc.x, dc.y);
        [unroll] for (int i = 0; i < 4; i++) {
            int3 q = int3(b * 2 + int2(i & 1, i >> 1), 0);
            changed = max(changed, abs(now_y.Load(q) - then_y.Load(q)));
        }
        float2 lr = float2(more_y.Load(int3(b, 0)), more_y.Load(int3(b + int2(half_size.x, 0), 0)));
        float2 tb = float2(more_y.Load(int3(b + int2(0, half_size.y), 0)), more_y.Load(int3(b + half_size, 0)));
        float2 di = more_c.Load(int3(b, 0));
        const float zero = 128.0 / 255;
        float2 sharp = c + (lr - zero) * side.x + (tb - zero) * side.y + (di - zero) * side.x * side.y;
        c = lerp(sharp, soft, smoothstep(14.0 / 255, 26.0 / 255, changed));
    }
    y = (y * 255 - 16) / 219;
    c = (c * 255 - 128) / 224;
    float r = y + 1.5748 * c.y, bl = y + 1.8556 * c.x;
    return float4(r, (y - 0.2126 * r - 0.0722 * bl) / 0.7152, bl, 1);
}
"#;

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let (mut code, mut errors) = (None, None);
    let blob = |b: ID3DBlob| unsafe {
        std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
    };
    let r = unsafe {
        D3DCompile(
            SHADERS.as_ptr() as *const _, SHADERS.len(), None, None, None, entry, target, 1 << 15, 0, &mut code, Some(&mut errors),
        )
    };
    if let Err(e) = r {
        return Err(anyhow!("shader: {e} {}", errors.map(|b| String::from_utf8_lossy(&blob(b)).into_owned()).unwrap_or_default()));
    }
    Ok(blob(code.context("shader without code")?))
}

/// The two planes of a picture: brightness, and colour at half the size.
pub struct Planes<V> {
    y: V,
    c: V,
}

pub type Targets = Planes<ID3D11RenderTargetView>;
pub type Inputs = Planes<ID3D11ShaderResourceView>;

/// Views of an NV12 texture; the format picks the plane.
pub fn targets(gpu: &Gpu, t: &ID3D11Texture2D) -> Result<Targets> {
    let view = |f| unsafe {
        let d = D3D11_RENDER_TARGET_VIEW_DESC { Format: f, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, ..Default::default() };
        let mut v = None;
        gpu.dev.CreateRenderTargetView(t, Some(&d), Some(&mut v)).map(|_| v.unwrap())
    };
    Ok(Planes { y: view(DXGI_FORMAT_R8_UNORM)?, c: view(DXGI_FORMAT_R8G8_UNORM)? })
}

pub fn inputs(gpu: &Gpu, t: &ID3D11Texture2D) -> Result<Inputs> {
    let view = |f| unsafe {
        let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: f,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
        };
        let mut v = None;
        gpu.dev.CreateShaderResourceView(t, Some(&d), Some(&mut v)).map(|_| v.unwrap())
    };
    Ok(Planes { y: view(DXGI_FORMAT_R8_UNORM)?, c: view(DXGI_FORMAT_R8G8_UNORM)? })
}

struct Painter {
    gpu: Gpu,
    vs: ID3D11VertexShader,
}

impl Painter {
    fn new(gpu: &Gpu) -> Result<Painter> {
        let mut vs = None;
        unsafe { gpu.dev.CreateVertexShader(&compile(s!("whole"), s!("vs_4_0"))?, None, Some(&mut vs))? };
        Ok(Painter { gpu: gpu.clone(), vs: vs.unwrap() })
    }

    fn shader(&self, entry: PCSTR) -> Result<ID3D11PixelShader> {
        let mut ps = None;
        unsafe { self.gpu.dev.CreatePixelShader(&compile(entry, s!("ps_4_0"))?, None, Some(&mut ps))? };
        Ok(ps.unwrap())
    }

    /// Runs `ps` for every pixel of the rectangle x, y, width, height.
    fn paint(&self, ps: &ID3D11PixelShader, from: &[Option<ID3D11ShaderResourceView>], to: &ID3D11RenderTargetView, r: [i32; 4]) {
        let c = &self.gpu.ctx;
        let port = D3D11_VIEWPORT {
            TopLeftX: r[0] as f32, TopLeftY: r[1] as f32, Width: r[2] as f32, Height: r[3] as f32, MinDepth: 0.0, MaxDepth: 1.0,
        };
        unsafe {
            c.OMSetRenderTargets(Some(&[Some(to.clone())]), None);
            c.RSSetViewports(Some(&[port]));
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vs, None);
            c.PSSetShader(ps, None);
            c.PSSetShaderResources(0, Some(from));
            c.Draw(3, 0);
            // Textures must not stay bound while others write to them.
            c.PSSetShaderResources(0, Some(&vec![None; from.len()]));
            c.OMSetRenderTargets(None, None);
        }
    }
}

/// Host side: makes the video picture and the detail picture from the screen.
pub struct Split {
    p: Painter,
    video: [ID3D11PixelShader; 2],
    detail: [ID3D11PixelShader; 2],
    size: (i32, i32),
}

impl Split {
    pub fn new(gpu: &Gpu, w: u32, h: u32) -> Result<Split> {
        let p = Painter::new(gpu)?;
        Ok(Split {
            video: [p.shader(s!("video_y"))?, p.shader(s!("video_c"))?],
            detail: [p.shader(s!("detail_y"))?, p.shader(s!("detail_c"))?],
            p,
            size: (w as i32, h as i32),
        })
    }

    pub fn video(&self, screen: &ID3D11ShaderResourceView, to: &Targets) {
        self.both(&self.video, screen, to);
    }
    pub fn detail(&self, screen: &ID3D11ShaderResourceView, to: &Targets) {
        self.both(&self.detail, screen, to);
    }
    fn both(&self, ps: &[ID3D11PixelShader; 2], screen: &ID3D11ShaderResourceView, to: &Targets) {
        let (from, (w, h)) = ([Some(screen.clone())], self.size);
        self.p.paint(&ps[0], &from, &to.y, [0, 0, w, h]);
        self.p.paint(&ps[1], &from, &to.c, [0, 0, w / 2, h / 2]);
    }
}

/// Client side: puts them back together.
pub struct Join {
    p: Painter,
    ps: ID3D11PixelShader,
    info: ID3D11Buffer,
}

impl Join {
    pub fn new(gpu: &Gpu) -> Result<Join> {
        let p = Painter::new(gpu)?;
        let d = D3D11_BUFFER_DESC {
            ByteWidth: 32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut info = None;
        unsafe { gpu.dev.CreateBuffer(&d, None, Some(&mut info))? };
        Ok(Join { ps: p.shader(s!("join"))?, p, info: info.unwrap() })
    }

    /// Draws at `at`, one to one. `more` is the video when the details were
    /// made, and the details.
    pub fn draw(&self, now: &Inputs, more: Option<(&Inputs, &Inputs)>, to: &ID3D11RenderTargetView, size: (i32, i32), at: (i32, i32)) {
        let mut info = [0u32; 8];
        info[..4].copy_from_slice(&[size.0 as u32, size.1 as u32, at.0 as u32, at.1 as u32]);
        info[4] = (more.is_some() as u8 as f32).to_bits();
        let mut from = vec![Some(now.y.clone()), Some(now.c.clone())];
        if let Some((then, more)) = more {
            from.extend([&then.y, &then.c, &more.y, &more.c].map(|v| Some(v.clone())));
        }
        unsafe {
            self.p.gpu.ctx.UpdateSubresource(&self.info, 0, None, info.as_ptr() as *const _, 0, 0);
            self.p.gpu.ctx.PSSetConstantBuffers(0, Some(&[Some(self.info.clone())]));
        }
        self.p.paint(&self.ps, &from, to, [at.0, at.1, size.0, size.1]);
    }
}

/// A page of coloured text on white and on black, as a hard test for colours.
pub fn text_page(w: i32, h: i32) -> Result<Vec<u8>> {
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::*;
    const INK: [u32; 8] = [0x00A000, 0x0000E0, 0xE04000, 0x0080FF, 0xC000C0, 0x909000, 0x808080, 0x00FF00];
    unsafe {
        let dc = CreateCompatibleDC(None);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32,
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let old = SelectObject(dc, bmp.into());
        SetBkMode(dc, TRANSPARENT);
        let mut y = 0;
        let mut row = 0usize;
        while y < h {
            let dark = row / 8 % 2 == 1;
            let tall = [15, 17, 20, 24][row / 2 % 4];
            let back = CreateSolidBrush(COLORREF(if dark { 0 } else { 0xFFFFFF }));
            FillRect(dc, &RECT { left: 0, top: y, right: w, bottom: y + tall + 6 }, back);
            let _ = DeleteObject(back.into());
            let face = if row % 2 == 0 { w!("Segoe UI") } else { w!("Consolas") };
            let f = CreateFontW(
                -tall, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, face,
            );
            let old_font = SelectObject(dc, f.into());
            for col in 0..w / 330 + 1 {
                SetTextColor(dc, COLORREF(INK[(row + col as usize) % INK.len()]));
                let t: Vec<u16> = format!("{row}.{col} The quick brown fox jumps, 0123").encode_utf16().collect();
                let _ = TextOutW(dc, 8 + col * 330, y + 2, &t);
            }
            SelectObject(dc, old_font);
            let _ = DeleteObject(f.into());
            y += tall + 6;
            row += 1;
        }
        let _ = GdiFlush();
        let mut px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
        px.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
        SelectObject(dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dc);
        Ok(px)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Average and largest difference of any colour channel.
    pub fn difference(a: &[u8], b: &[u8]) -> (f64, u8) {
        let d = a.chunks_exact(4).zip(b.chunks_exact(4)).flat_map(|(a, b)| (0..3).map(|i| a[i].abs_diff(b[i])));
        let (sum, max, n) = d.fold((0u64, 0, 0u64), |s, d| (s.0 + d as u64, s.1.max(d), s.2 + 1));
        (sum as f64 / n as f64, max)
    }

    struct Bench {
        gpu: Gpu,
        split: Split,
        join: Join,
        size: (i32, i32),
    }

    impl Bench {
        fn new(w: i32, h: i32) -> Bench {
            let gpu = Gpu::software().unwrap();
            Bench { split: Split::new(&gpu, w as u32, h as u32).unwrap(), join: Join::new(&gpu).unwrap(), gpu, size: (w, h) }
        }
        fn texture(&self, w: i32, h: i32, f: DXGI_FORMAT) -> ID3D11Texture2D {
            self.gpu.texture(w as u32, h as u32, f, 1, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE, false).unwrap()
        }
        fn read(&self, t: &ID3D11Texture2D) -> ID3D11ShaderResourceView {
            let mut v = None;
            unsafe { self.gpu.dev.CreateShaderResourceView(t, None, Some(&mut v)).unwrap() };
            v.unwrap()
        }
        fn write(&self, t: &ID3D11Texture2D) -> ID3D11RenderTargetView {
            let mut v = None;
            unsafe { self.gpu.dev.CreateRenderTargetView(t, None, Some(&mut v)).unwrap() };
            v.unwrap()
        }
        /// Video and details of an image, in ordinary textures.
        fn split(&self, px: &[u8]) -> [Inputs; 2] {
            let (w, h) = self.size;
            let t = self.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM);
            unsafe { self.gpu.ctx.UpdateSubresource(&t, 0, None, px.as_ptr() as *const _, w as u32 * 4, 0) };
            let screen = self.read(&t);
            [false, true].map(|detail| {
                let (y, c) = (self.texture(w, h, DXGI_FORMAT_R8_UNORM), self.texture(w / 2, h / 2, DXGI_FORMAT_R8G8_UNORM));
                let to = Planes { y: self.write(&y), c: self.write(&c) };
                if detail { self.split.detail(&screen, &to) } else { self.split.video(&screen, &to) }
                Planes { y: self.read(&y), c: self.read(&c) }
            })
        }
        fn join(&self, now: &Inputs, more: Option<(&Inputs, &Inputs)>) -> Vec<u8> {
            let t = self.texture(self.size.0, self.size.1, DXGI_FORMAT_B8G8R8A8_UNORM);
            self.join.draw(now, more, &self.write(&t), self.size, (0, 0));
            self.gpu.read_bgra(&t).unwrap().2
        }
    }

    #[test]
    fn details_bring_back_every_colour() {
        let b = Bench::new(666, 402);
        let page = text_page(666, 402).unwrap();
        let [video, more] = b.split(&page);
        let (plain, _) = difference(&page, &b.join(&video, None));
        let (fine, worst) = difference(&page, &b.join(&video, Some((&video, &more))));
        println!("average error {plain:.2} without details, {fine:.2} with; worst {worst}");
        assert!(plain > 3.0, "{plain}");
        assert!(fine < 1.0 && worst <= 8, "{fine}, {worst}");
    }

    #[test]
    fn old_details_do_not_spoil_a_new_image() {
        let b = Bench::new(640, 400);
        let page = text_page(640, 400).unwrap();
        let [then, more] = b.split(&page);
        // The upper half scrolled by three lines, the lower half did not.
        let mut new = page.clone();
        new.copy_within(3 * 640 * 4..200 * 640 * 4, 0);
        let [now, _] = b.split(&new);
        let shown = b.join(&now, Some((&then, &more)));
        let (plain, half) = (b.join(&now, None), 197 * 640 * 4);
        let up = |x: &[u8]| difference(&new[..half], &x[..half]).0;
        assert!(up(&shown) < up(&plain) * 1.05, "{} against {}", up(&shown), up(&plain));
        assert!(difference(&new[half + 16 * 640 * 4..], &shown[half + 16 * 640 * 4..]).0 < 1.0);
    }
}
