// FORK: GPUI rasterizes SVGs at a requested size. Keep preview zoom and pan
// here so the workspace and buffer lifecycle can follow upstream.

use std::{sync::Arc, time::Duration};

use gpui::{
    AnyElement, App, Bounds, Context, DevicePixels, DispatchPhase, Element, ElementId, Entity,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParsedSvg, PinchEvent, Pixels, Point, RenderImage,
    SMOOTH_SVG_SCALE_FACTOR, ScrollDelta, ScrollEvent, Size, Style, SvgRenderer, SvgSize, Window,
    div, img, point, px, size,
};
use ui::{prelude::*, utils::fit_image_scale};

use super::SvgPreviewView;

/// Zoom is relative to the "contain" fit, so 1.0 fills the view.
const MIN_RELATIVE_ZOOM: f32 = 0.05;
const MAX_RELATIVE_ZOOM: f32 = 100.0;
const SCROLL_LINE_MULTIPLIER: f32 = 20.0;
const FIT_EPSILON: f32 = 0.001;
const RENDER_SCALE_TOLERANCE: f32 = 0.05;
const MAX_RENDER_DIMENSION: f32 = 8192.0;
const RERENDER_DELAY: Duration = Duration::from_millis(120);

struct SvgDocument {
    parsed: ParsedSvg,
    size: Size<f32>,
}

impl SvgDocument {
    fn render(&self, renderer: &SvgRenderer, scale: f32) -> Result<Arc<RenderImage>, usvg::Error> {
        let scale = (scale * SMOOTH_SVG_SCALE_FACTOR)
            .min(MAX_RENDER_DIMENSION / self.size.width.max(self.size.height));
        let pixels = |dimension: f32| {
            DevicePixels((dimension * scale).ceil().clamp(1.0, MAX_RENDER_DIMENSION) as i32)
        };
        let pixel_size = size(pixels(self.size.width), pixels(self.size.height));
        renderer.render_parsed(&self.parsed, SvgSize::ExactSize(pixel_size))
    }
}

pub(super) struct SvgPreviewImage {
    pub(super) image: Arc<RenderImage>,
    document: Arc<SvgDocument>,
}

impl SvgPreviewImage {
    pub(super) fn from_source(
        renderer: &SvgRenderer,
        source: &[u8],
        scale: f32,
    ) -> Result<Self, usvg::Error> {
        let parsed = renderer.parse_svg(source)?;
        // GPUI's ParsedSvg does not expose dimensions. Layout needs the
        // intrinsic size independently of the current raster resolution.
        let dimensions = usvg::Tree::from_data(
            source,
            &usvg::Options::default(),
            &usvg::Resolvers::default(),
        )?
        .size();
        let document = Arc::new(SvgDocument {
            parsed,
            size: size(dimensions.width(), dimensions.height()),
        });
        let image = document.render(renderer, scale)?;
        Ok(Self { image, document })
    }
}

pub(super) struct SvgPreviewZoom {
    relative_zoom: f32,
    // Keep the pan position relative to the fitted image when the window resizes.
    pan_offset: Point<f32>,
    restore_view: Option<(f32, Point<f32>)>,
    requested_render_scale: f32,
    last_mouse_position: Option<Point<Pixels>>,
    container_bounds: Option<Bounds<Pixels>>,
    loading_svg: bool,
}

impl Default for SvgPreviewZoom {
    fn default() -> Self {
        Self {
            relative_zoom: 1.0,
            pan_offset: Point::default(),
            restore_view: None,
            requested_render_scale: 1.0,
            last_mouse_position: None,
            container_bounds: None,
            loading_svg: false,
        }
    }
}

impl SvgPreviewZoom {
    pub(super) fn begin_source_load(&mut self) -> f32 {
        self.loading_svg = true;
        self.requested_render_scale
    }

    pub(super) fn finish_source_load(&mut self) {
        self.loading_svg = false;
    }
}

impl SvgPreviewView {
    fn request_render_scale(
        &mut self,
        zoom: f32,
        delay: Option<Duration>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // The old image stays visible during edits. Its layout must not cancel
        // the task that's loading the new SVG.
        if self.zoom.loading_svg {
            return;
        }
        let Some(Ok(current)) = &self.current_svg else {
            return;
        };
        let document = current.document.clone();
        let maximum_scale = MAX_RENDER_DIMENSION
            / (document.size.width.max(document.size.height) * SMOOTH_SVG_SCALE_FACTOR);
        let scale = (zoom * window.scale_factor()).min(maximum_scale);
        if (scale / self.zoom.requested_render_scale - 1.0).abs() <= RENDER_SCALE_TOLERANCE {
            return;
        }

        self.zoom.requested_render_scale = scale;
        let renderer = cx.svg_renderer();
        self._refresh = cx.spawn_in(window, async move |this, cx| {
            if let Some(delay) = delay {
                cx.background_executor().timer(delay).await;
            }
            let result = cx
                .background_spawn(async move {
                    let image = document.render(&renderer, scale)?;
                    Ok::<_, usvg::Error>(SvgPreviewImage { image, document })
                })
                .await;

            this.update_in(cx, |view, window, cx| {
                let current = result.map_err(|error| error.to_string().into());
                view.set_current(Some(current), window, cx);
            })
            .ok();
        });
    }

    pub(super) fn render_zoomed_image(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("svg-preview-container")
            .size_full()
            .overflow_hidden()
            .cursor(if self.zoom.last_mouse_position.is_some() {
                gpui::CursorStyle::ClosedHand
            } else {
                gpui::CursorStyle::OpenHand
            })
            .on_scroll(cx.listener(Self::handle_scroll_wheel))
            .on_pinch(cx.listener(Self::handle_pinch))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::handle_mouse_up))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .child(SvgContentElement { view: cx.entity() })
    }

    pub(super) fn image_size(&self) -> Option<Size<f32>> {
        let Some(Ok(image)) = self.current_svg.as_ref() else {
            return None;
        };
        Some(image.document.size)
    }

    fn fit_zoom(container_bounds: Bounds<Pixels>, image_size: Size<f32>) -> f32 {
        fit_image_scale(container_bounds.size, image_size, f32::INFINITY)
    }

    fn current_fit_zoom(&self) -> Option<f32> {
        let fit_zoom = Self::fit_zoom(self.zoom.container_bounds?, self.image_size()?);
        (fit_zoom > 0.0).then_some(fit_zoom)
    }

    pub(super) fn is_fit(&self) -> bool {
        (self.zoom.relative_zoom - 1.0).abs() < FIT_EPSILON
            && self.zoom.pan_offset.x.abs() < FIT_EPSILON
            && self.zoom.pan_offset.y.abs() < FIT_EPSILON
    }

    pub(super) fn toggle_fit(&mut self, cx: &mut Context<Self>) {
        if self.is_fit() {
            let actual_size_view = self
                .current_fit_zoom()
                .map(|fit_zoom| (1.0 / fit_zoom, Point::default()));
            if let Some((relative_zoom, pan_offset)) =
                self.zoom.restore_view.take().or(actual_size_view)
            {
                self.zoom.relative_zoom = relative_zoom.clamp(MIN_RELATIVE_ZOOM, MAX_RELATIVE_ZOOM);
                self.zoom.pan_offset = pan_offset;
            }
        } else {
            self.zoom.restore_view = Some((self.zoom.relative_zoom, self.zoom.pan_offset));
            self.zoom.relative_zoom = 1.0;
            self.zoom.pan_offset = Point::default();
        }
        cx.notify();
    }

    fn zoom_at(&mut self, factor: f32, position: Point<Pixels>, cx: &mut Context<Self>) {
        let (Some(fit_zoom), Some(bounds)) = (self.current_fit_zoom(), self.zoom.container_bounds)
        else {
            return;
        };
        let old_zoom = self.zoom.relative_zoom;
        self.zoom.relative_zoom = (old_zoom * factor).clamp(MIN_RELATIVE_ZOOM, MAX_RELATIVE_ZOOM);
        let zoom_ratio = self.zoom.relative_zoom / old_zoom;

        let center = bounds.center();
        let mouse_offset = point(
            f32::from(position.x - center.x) / fit_zoom,
            f32::from(position.y - center.y) / fit_zoom,
        );
        self.zoom.pan_offset = point(
            self.zoom.pan_offset.x + (mouse_offset.x - self.zoom.pan_offset.x) * (1.0 - zoom_ratio),
            self.zoom.pan_offset.y + (mouse_offset.y - self.zoom.pan_offset.y) * (1.0 - zoom_ratio),
        );
        cx.notify();
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta: f32 = match event.delta {
            ScrollDelta::Pixels(pixels) => pixels.y.into(),
            ScrollDelta::Lines(lines) => lines.y * SCROLL_LINE_MULTIPLIER,
        };
        let factor = if delta > 0.0 {
            1.0 + delta.abs() * 0.01
        } else {
            1.0 / (1.0 + delta.abs() * 0.01)
        };
        self.zoom_at(factor, event.position, cx);
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_at(1.0 + event.delta, event.position, cx);
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.zoom.last_mouse_position = Some(event.position);
        cx.notify();
    }

    fn handle_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.zoom.last_mouse_position = None;
        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(last_position) = self.zoom.last_mouse_position else {
            return;
        };
        if let Some(fit_zoom) = self.current_fit_zoom() {
            let delta = event.position - last_position;
            self.zoom.pan_offset = point(
                self.zoom.pan_offset.x + f32::from(delta.x) / fit_zoom,
                self.zoom.pan_offset.y + f32::from(delta.y) / fit_zoom,
            );
        }
        self.zoom.last_mouse_position = Some(event.position);
        cx.notify();
    }
}

struct SvgContentElement {
    view: Entity<SvgPreviewView>,
}

impl Element for SvgContentElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<(AnyElement, bool)>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (
            window.request_layout(
                Style {
                    size: size(relative(1.).into(), relative(1.).into()),
                    ..Default::default()
                },
                [],
                cx,
            ),
            (),
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let is_initial_layout = self.view.update(cx, |view, _cx| {
            let is_initial_layout = view.zoom.container_bounds.is_none();
            view.zoom.container_bounds = Some(bounds);
            is_initial_layout
        });

        let view = self.view.read(cx);
        let Some(Ok(image)) = &view.current_svg else {
            return None;
        };
        let image_size = image.document.size;
        let image = image.image.clone();
        let is_dragging = view.zoom.last_mouse_position.is_some();

        // Recomputing the fit on every layout keeps the image proportional to
        // the view when the window is resized.
        let fit_zoom = SvgPreviewView::fit_zoom(bounds, image_size);
        if fit_zoom <= 0.0 {
            return None;
        }
        let zoom = fit_zoom * view.zoom.relative_zoom;
        let delay = (!is_initial_layout).then_some(RERENDER_DELAY);
        self.view.update(cx, |view, cx| {
            view.request_render_scale(zoom, delay, window, cx)
        });
        let view = self.view.read(cx);
        let scaled_width = px(image_size.width * zoom);
        let scaled_height = px(image_size.height * zoom);
        let left =
            bounds.size.width / 2.0 - scaled_width / 2.0 + px(view.zoom.pan_offset.x * fit_zoom);
        let top =
            bounds.size.height / 2.0 - scaled_height / 2.0 + px(view.zoom.pan_offset.y * fit_zoom);

        let mut content = div()
            .relative()
            .size_full()
            .child(
                div()
                    .absolute()
                    .left(left)
                    .top(top)
                    .w(scaled_width)
                    .h(scaled_height)
                    .child(img(image).size_full().with_fallback(|| {
                        h_flex()
                            .p_4()
                            .gap_2()
                            .child(Icon::new(IconName::Warning))
                            .child("Failed to load SVG image")
                            .into_any_element()
                    })),
            )
            .into_any_element();
        content.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
        Some((content, is_dragging))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((mut content, is_dragging)) = prepaint.take() else {
            return;
        };

        // Stop dragging even when the mouse is released outside the preview.
        if is_dragging {
            let view = self.view.downgrade();
            window.on_mouse_event(move |_event: &MouseUpEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble
                    && let Some(view) = view.upgrade()
                {
                    view.update(cx, |view, cx| {
                        view.zoom.last_mouse_position = None;
                        cx.notify();
                    });
                }
            });
        }

        content.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use editor::Editor;
    use fs::{FakeFs, Fs};
    use gpui::TestAppContext;
    use project::Project;
    use settings::SettingsStore;
    use workspace::Workspace;

    use super::*;

    #[gpui::test]
    async fn test_svg_preview_zoom_resize_and_return_to_source(cx: &mut TestAppContext) {
        const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="120"><rect width="160" height="120" fill="blue"/></svg>"#;

        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new("/project");
        fs.create_dir(root).await.expect("create project directory");
        let path = root.join("shape.svg");
        fs.insert_file(&path, SVG.as_bytes().to_vec()).await;
        let project = Project::test(fs, [root], cx).await;
        let project_path = project
            .read_with(cx, |project, cx| project.find_project_path(&path, cx))
            .expect("SVG project path");
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        cx.simulate_resize(size(px(800.), px(600.)));
        workspace.update_in(cx, |workspace, window, cx| {
            SvgPreviewView::open_for_project_path(project_path, workspace, window, cx);
        });
        cx.run_until_parked();
        let view = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item(cx)?.downcast::<SvgPreviewView>()
            })
            .expect("SVG opens as a preview");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let (initial_fit, panned_offset) = view.update_in(cx, |view, window, cx| {
            assert_eq!(view.image_size(), Some(size(160.0, 120.0)));
            let bounds = view.zoom.container_bounds.expect("laid-out SVG preview");
            let fit = view.current_fit_zoom().expect("initial SVG scale");
            assert!(fit > 1.0);
            let anchor_offset = point(px(32.), px(16.));
            let anchor = bounds.center() + anchor_offset;
            view.zoom_at(2.0, anchor, cx);
            assert_eq!(view.zoom.relative_zoom, 2.0);
            let unscaled_offset = point(
                f32::from(anchor_offset.x) / fit,
                f32::from(anchor_offset.y) / fit,
            );
            assert_eq!(
                view.zoom.pan_offset,
                point(-unscaled_offset.x, -unscaled_offset.y)
            );

            let starting_pan = view.zoom.pan_offset;
            let drag_delta = point(px(24.), px(-12.));
            view.zoom.last_mouse_position = Some(anchor);
            view.handle_mouse_move(
                &MouseMoveEvent {
                    position: anchor + drag_delta,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                },
                window,
                cx,
            );
            assert_eq!(
                view.zoom.pan_offset,
                starting_pan + point(f32::from(drag_delta.x) / fit, f32::from(drag_delta.y) / fit)
            );
            view.zoom.last_mouse_position = None;
            (fit, view.zoom.pan_offset)
        });

        cx.simulate_resize(size(px(400.), px(300.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            assert!(view.current_fit_zoom().expect("resize fit") < initial_fit);
            assert_eq!(view.zoom.relative_zoom, 2.0);
            assert_eq!(view.zoom.pan_offset, panned_offset);
            view.show_source(window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let editor = workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("source editor replaces preview");
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("same source buffer");
            assert_eq!(buffer.read(cx).text(), SVG);
        });
    }
}
