use crate::util::ResultExt;
use crate::{
    App, Bounds, DefiniteLength, Element, ElementId, GlobalElementId, Hitbox, InspectorElementId,
    InteractiveElement, Interactivity, IntoElement, LayoutId, Length, ObjectFit, Pixels,
    RenderImage, StyleRefinement, Styled, Window, px,
};
use std::sync::Arc;

use super::StatefulInteractiveElement;

/// Style an image element.
pub trait StyledImage: Sized {
    /// Set the object fit for the image.
    fn object_fit(self, object_fit: ObjectFit) -> Self;
}

/// An image element. It shows pixels that the app has decoded: GPUI has no image codecs.
pub struct Img {
    interactivity: Box<Interactivity>,
    image: Arc<RenderImage>,
    object_fit: ObjectFit,
}

/// Create a new image element.
#[track_caller]
pub fn img(image: Arc<RenderImage>) -> Img {
    Img {
        interactivity: Interactivity::new(),
        image,
        object_fit: ObjectFit::Contain,
    }
}

impl StyledImage for Img {
    fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.object_fit = object_fit;
        self
    }
}

impl Element for Img {
    type RequestLayoutState = ();
    type PrepaintState = Option<Hitbox>;

    fn id(&self) -> Option<ElementId> {
        self.interactivity.element_id.clone()
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        self.interactivity.source_location()
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let image_size = self.image.size(0).map(|edge| edge.0 as f32);
        let layout_id = self.interactivity.request_layout(
            global_id,
            inspector_id,
            window,
            cx,
            |mut style, window, cx| {
                style.aspect_ratio = Some(image_size.width / image_size.height);

                if let Length::Auto = style.size.width {
                    let width = match style.size.height {
                        Length::Definite(DefiniteLength::Absolute(height)) => {
                            image_size.width * height.to_pixels(window.rem_size()).0
                                / image_size.height
                        }
                        _ => image_size.width,
                    };
                    style.size.width = Length::Definite(px(width).into());
                }

                if let Length::Auto = style.size.height {
                    let height = match style.size.width {
                        Length::Definite(DefiniteLength::Absolute(width)) => {
                            image_size.height * width.to_pixels(window.rem_size()).0
                                / image_size.width
                        }
                        _ => image_size.height,
                    };
                    style.size.height = Length::Definite(px(height).into());
                }

                window.request_layout(style, None, cx)
            },
        );
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.interactivity.prepaint(
            global_id,
            inspector_id,
            bounds,
            bounds.size,
            window,
            cx,
            |_, _, hitbox, _, _| hitbox,
        )
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.interactivity.paint(
            global_id,
            inspector_id,
            bounds,
            hitbox.as_ref(),
            window,
            cx,
            |style, window, _| {
                let new_bounds = self.object_fit.get_bounds(bounds, self.image.size(0));
                let corner_radii = style
                    .corner_radii
                    .to_pixels(window.rem_size())
                    .clamp_radii_for_quad_size(new_bounds.size);
                window
                    .paint_image(new_bounds, corner_radii, self.image.clone(), 0, false)
                    .log_err();
            },
        )
    }
}

impl Styled for Img {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.interactivity.base_style
    }
}

impl InteractiveElement for Img {
    fn interactivity(&mut self) -> &mut Interactivity {
        &mut self.interactivity
    }
}

impl IntoElement for Img {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl StatefulInteractiveElement for Img {}
