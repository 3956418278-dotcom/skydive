use crate::perception::PerceptionEngine;
use skydive_core::{
    GuideRequest, GuideSpecItem, OverlayPrimitive, Point, Rect, RgbaColor, SessionMode,
    SkydiveError,
};

pub struct GuidanceController;

impl GuidanceController {
    pub fn build_primitives(
        req: &GuideRequest,
        mode: SessionMode,
        perception: &PerceptionEngine,
    ) -> Result<Vec<OverlayPrimitive>, SkydiveError> {
        let mut out = Vec::with_capacity(req.items.len());
        for item in &req.items {
            match item {
                GuideSpecItem::Box {
                    element_id,
                    rect,
                    label,
                    color,
                    pulse,
                } => {
                    let resolved_rect = resolve_rect(rect.as_ref(), element_id.as_deref(), mode, perception)?;
                    out.push(OverlayPrimitive::HighlightBox {
                        rect: resolved_rect,
                        label: label.clone(),
                        color: color.clone().unwrap_or(RgbaColor::CYAN),
                        pulse: *pulse,
                    });
                }
                GuideSpecItem::Arrow {
                    from,
                    to,
                    to_element_id,
                    color,
                } => {
                    let dst = if let Some(pt) = to {
                        *pt
                    } else if let Some(eid) = to_element_id {
                        let el = perception
                            .find_element(mode, eid)
                            .ok_or_else(|| SkydiveError::ElementNotFound(eid.clone()))?;
                        el.bounds.center()
                    } else {
                        return Err(SkydiveError::InvalidInput(
                            "arrow requires 'to' or 'to_element_id'".into(),
                        ));
                    };
                    out.push(OverlayPrimitive::Arrow {
                        from: *from,
                        to: dst,
                        color: color.clone().unwrap_or(RgbaColor::CYAN),
                    });
                }
                GuideSpecItem::Callout {
                    anchor,
                    element_id,
                    title,
                    body,
                    color,
                } => {
                    let pt = if let Some(p) = anchor {
                        *p
                    } else if let Some(eid) = element_id {
                        let el = perception
                            .find_element(mode, eid)
                            .ok_or_else(|| SkydiveError::ElementNotFound(eid.clone()))?;
                        Point {
                            x: el.bounds.x + (el.bounds.width as i32) / 2,
                            y: el.bounds.y,
                        }
                    } else {
                        return Err(SkydiveError::InvalidInput(
                            "callout requires 'anchor' or 'element_id'".into(),
                        ));
                    };
                    out.push(OverlayPrimitive::Callout {
                        anchor: pt,
                        title: title.clone(),
                        body: body.clone(),
                        color: color.clone().unwrap_or(RgbaColor::CYAN),
                    });
                }
                GuideSpecItem::Spotlight {
                    element_id,
                    cutout,
                    dim_alpha,
                } => {
                    let resolved =
                        resolve_rect(cutout.as_ref(), element_id.as_deref(), mode, perception)?;
                    out.push(OverlayPrimitive::Spotlight {
                        cutout: resolved,
                        dim_alpha: *dim_alpha,
                    });
                }
                GuideSpecItem::Cursor {
                    point,
                    element_id,
                    label,
                    style,
                    color,
                    glide,
                } => {
                    let pt = if let Some(p) = point {
                        *p
                    } else if let Some(eid) = element_id {
                        let el = perception
                            .find_element(mode, eid)
                            .ok_or_else(|| SkydiveError::ElementNotFound(eid.clone()))?;
                        el.bounds.center()
                    } else {
                        return Err(SkydiveError::InvalidInput(
                            "cursor guide requires 'point' or 'element_id'".into(),
                        ));
                    };
                    out.push(OverlayPrimitive::AgentCursor {
                        point: pt,
                        label: label.clone(),
                        style: *style,
                        color: color.unwrap_or(RgbaColor::CYAN),
                        glide: *glide,
                    });
                }
                GuideSpecItem::Steps { items } => {
                    for s in items {
                        let pos = if let Some(p) = s.position {
                            p
                        } else if let Some(eid) = &s.element_id {
                            let el = perception
                                .find_element(mode, eid)
                                .ok_or_else(|| SkydiveError::ElementNotFound(eid.clone()))?;
                            Point {
                                x: el.bounds.x,
                                y: el.bounds.y,
                            }
                        } else {
                            return Err(SkydiveError::InvalidInput(
                                "step badge requires 'position' or 'element_id'".into(),
                            ));
                        };
                        out.push(OverlayPrimitive::StepBadge {
                            position: pos,
                            step: s.step,
                            label: s.label.clone(),
                            color: RgbaColor::EMERALD,
                        });
                    }
                }
            }
        }
        Ok(out)
    }
}

fn resolve_rect(
    rect: Option<&Rect>,
    element_id: Option<&str>,
    mode: SessionMode,
    perception: &PerceptionEngine,
) -> Result<Rect, SkydiveError> {
    if let Some(r) = rect {
        return Ok(*r);
    }
    if let Some(eid) = element_id {
        let el = perception
            .find_element(mode, eid)
            .ok_or_else(|| SkydiveError::ElementNotFound(eid.to_string()))?;
        return Ok(el.bounds);
    }
    Err(SkydiveError::InvalidInput(
        "guide primitive requires 'rect' or 'element_id'".into(),
    ))
}
