use std::{io::Cursor, sync::Arc};

use hayro::{RenderCache, RenderSettings, hayro_syntax::Pdf};
use image::RgbaImage;

use crate::{PreviewError, render_page};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Image,
    Svg,
    Pdf,
}

impl ResourceKind {
    pub fn from_path(path: &str) -> Option<Self> {
        match path.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "svg" | "svgz" => Some(Self::Svg),
            "pdf" => Some(Self::Pdf),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tiff" | "tif" | "ico" => {
                Some(Self::Image)
            }
            _ => None,
        }
    }
}

pub struct Resource {
    pub image: RgbaImage,
    pub pdf: Option<Arc<Pdf>>,
}

pub fn load_resource(kind: ResourceKind, bytes: Vec<u8>) -> Result<Resource, PreviewError> {
    let mut pdf = None;
    let image = match kind {
        ResourceKind::Image => {
            let mut reader = image::ImageReader::new(Cursor::new(bytes))
                .with_guessed_format()
                .map_err(|error| PreviewError::Resource(error.to_string()))?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(16384);
            limits.max_image_height = Some(16384);
            reader.limits(limits);
            let image = reader
                .decode()
                .map_err(|error| PreviewError::Resource(error.to_string()))?;
            if image.width().max(image.height()) > 4096 {
                image.thumbnail(4096, 4096).into_rgba8()
            } else {
                image.into_rgba8()
            }
        }
        ResourceKind::Svg => {
            let pixmap = render_page(&bytes, 144)?;
            RgbaImage::from_raw(pixmap.width(), pixmap.height(), pixmap.take_demultiplied())
                .ok_or(PreviewError::Allocation)?
        }
        ResourceKind::Pdf => {
            let document = Arc::new(
                Pdf::new(bytes).map_err(|error| PreviewError::Resource(format!("{error:?}")))?,
            );
            let image = render_pdf_page(&document, 0)?;
            pdf = Some(document);
            image
        }
    };
    Ok(Resource { image, pdf })
}

pub fn render_pdf_page(pdf: &Pdf, index: usize) -> Result<RgbaImage, PreviewError> {
    let page = pdf
        .pages()
        .get(index)
        .ok_or_else(|| PreviewError::Resource("PDF 页面不存在".into()))?;
    let (width, height) = page.render_dimensions();
    if !width.is_finite() || !height.is_finite() || width <= 0. || height <= 0. {
        return Err(PreviewError::Resource("PDF 页面尺寸无效".into()));
    }
    let scale = (4096. / width.max(height)).min(2.);
    let settings = RenderSettings {
        x_scale: scale,
        y_scale: scale,
        width: Some((width * scale).ceil() as u16),
        height: Some((height * scale).ceil() as u16),
        bg_color: hayro::vello_cpu::color::palette::css::WHITE,
    };
    let pixmap = hayro::render(page, &RenderCache::new(), &Default::default(), &settings);
    RgbaImage::from_raw(
        pixmap.width().into(),
        pixmap.height().into(),
        pixmap.data_as_u8_slice().to_vec(),
    )
    .ok_or(PreviewError::Allocation)
}
