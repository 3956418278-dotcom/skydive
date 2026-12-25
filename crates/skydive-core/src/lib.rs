//! Pure OS-agnostic domain models, configuration, errors, and adapter port traits.

pub mod config;
pub mod error;
pub mod model;
pub mod ports;

pub use config::*;
pub use error::{Result, SkydiveError};
pub use model::*;
pub use ports::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ergonomic_json_deserialization_defaults() {
        let obs: ObserveRequest = serde_json::from_str("{}").unwrap();
        assert!(obs.include_screenshot);
        assert!(obs.include_a11y);
        assert!(obs.annotate);
        assert_eq!(obs.region, ObserveRegion::Full);

        let obs_rect: ObserveRequest = serde_json::from_str(
            r#"{"region":{"x":10,"y":20,"width":300,"height":200}}"#,
        )
        .unwrap();
        assert_eq!(
            obs_rect.region,
            ObserveRegion::Rect(Rect {
                x: 10,
                y: 20,
                width: 300,
                height: 200
            })
        );

        let t_el: ActionTarget = serde_json::from_str(r#"{"element_id":"m5"}"#).unwrap();
        assert!(matches!(t_el, ActionTarget::ElementId { element_id } if element_id == "m5"));

        let t_pt: ActionTarget = serde_json::from_str(r#"{"x":100,"y":200}"#).unwrap();
        assert!(matches!(t_pt, ActionTarget::Point { x: 100, y: 200 }));

        let t_q: ActionTarget = serde_json::from_str(r#"{"name_contains":"Save"}"#).unwrap();
        assert!(matches!(t_q, ActionTarget::Query { name_contains, .. } if name_contains == "Save"));
    }
}
