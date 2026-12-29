pub use hayro::hayro_syntax::Pdf;
mod resource;
pub use resource::{Resource, ResourceKind, load_resource, render_pdf_page};
use resvg::{tiny_skia, usvg};

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("无法预览资源：{0}")]
    Resource(String),
    #[error("无法解析预览页面：{0}")]
    Svg(#[from] usvg::Error),
    #[error("无法分配预览页面缓冲区")]
    Allocation,
    #[error("无法编码预览页面：{0}")]
    Encoding(String),
}

pub fn render_page(svg: &[u8], dpi: u16) -> Result<tiny_skia::Pixmap, PreviewError> {
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default())?;
    let size = tree.size();
    let longest = size.width().max(size.height());
    let scale = (f32::from(dpi.clamp(24, 300)) / 72.0).min(4096.0 / longest);
    let width = (size.width() * scale).round().max(1.0) as u32;
    let height = (size.height() * scale).round().max(1.0) as u32;
    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or(PreviewError::Allocation)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap)
}

pub fn render_page_png(svg: &[u8], dpi: u16) -> Result<Vec<u8>, PreviewError> {
    render_page(svg, dpi)?
        .encode_png()
        .map_err(|error| PreviewError::Encoding(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_typst_viewbox_at_requested_dpi_and_caps_large_pages() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 720 72"><rect width="720" height="72" fill="red"/></svg>"#;
        let png = render_page_png(svg, 144).unwrap();
        let image = tiny_skia::Pixmap::decode_png(&png).unwrap();
        assert_eq!((image.width(), image.height()), (1440, 144));
        assert_eq!(image.pixel(0, 0).unwrap().red(), 255);

        let oversized = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8192 32"/>"#;
        let png = render_page_png(oversized, 300).unwrap();
        let image = tiny_skia::Pixmap::decode_png(&png).unwrap();
        assert_eq!((image.width(), image.height()), (4096, 16));
    }
}
