use super::*;
use typzed_preview::{Resource, ResourceKind, load_resource, render_pdf_page};

pub(super) struct ResourceTab {
    image: Option<Arc<RenderImage>>,
    pdf: Option<Arc<typzed_preview::Pdf>>,
    page: usize,
    task: Option<Task<()>>,
    error: Option<String>,
}

impl TypzedView {
    pub(super) fn open_resource(
        &mut self,
        kind: ResourceKind,
        bytes: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        self.resource = Some(ResourceTab {
            image: None,
            pdf: None,
            page: 0,
            task: None,
            error: None,
        });
        self.load_resource_page(0, move || load_resource(kind, bytes), cx);
    }

    fn load_resource_page(
        &mut self,
        page: usize,
        load: impl FnOnce() -> Result<Resource, typzed_preview::PreviewError> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.resource.as_mut() else {
            return;
        };
        tab.error = None;
        tab.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    load().map(|resource| (render_frame(resource.image), resource.pdf))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(tab) = this.resource.as_mut() else {
                    return;
                };
                tab.task = None;
                match result {
                    Ok((image, pdf)) => {
                        tab.image = Some(image);
                        tab.pdf = pdf;
                        tab.page = page;
                    }
                    Err(error) => tab.error = Some(error.to_string()),
                }
                cx.notify();
            });
        }));
    }

    fn resource_page(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(pdf) = self.resource.as_ref().and_then(|tab| tab.pdf.clone()) else {
            return;
        };
        self.load_resource_page(
            index,
            move || {
                Ok(Resource {
                    image: render_pdf_page(&pdf, index)?,
                    pdf: Some(pdf),
                })
            },
            cx,
        );
    }

    pub(super) fn render_resource(
        &self,
        tab: &ResourceTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut panel = v_flex().size_full().min_h_0().bg(cx.theme().muted);
        if let Some(pdf) = &tab.pdf {
            let index = tab.page;
            let count = pdf.pages().len();
            panel =
                panel.child(
                    h_flex()
                        .h(px(36.))
                        .gap_2()
                        .items_center()
                        .justify_center()
                        .child(
                            tool("pdf-previous", IconName::ChevronLeft, "上一页")
                                .disabled(index == 0 || tab.task.is_some())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.resource_page(index.saturating_sub(1), cx)
                                })),
                        )
                        .child(format!("{} / {}", index + 1, count))
                        .child(
                            tool("pdf-next", IconName::ChevronRight, "下一页")
                                .disabled(index + 1 >= count || tab.task.is_some())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.resource_page(index + 1, cx)
                                })),
                        ),
                );
        }
        panel
            .when_some(tab.error.clone(), |panel, error| {
                panel.child(div().p_3().child(error))
            })
            .when_some(tab.image.clone(), |panel, image| {
                panel.child(div().flex_1().min_h_0().p_4().child(img(image).size_full()))
            })
    }

    pub(super) fn resource_loading(&self) -> bool {
        self.resource.as_ref().is_some_and(|tab| tab.task.is_some())
    }
}
