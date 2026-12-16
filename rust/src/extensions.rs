//! First-party extensions (spec 5): `include`.

use std::sync::Arc;

use crate::api::{DiagnosticCode, ValueKind};
use crate::diagnostic::describe;
use crate::error::DiagnosticError;
use crate::shared::{Code, LocatedDiagnostic, Place, Step};
use crate::written::{handles_locate, ExpandedValue, Extension, ExtensionFailure, ExtensionUse};

fn bad_path(place: Place, via: Vec<Step>, detail: Option<&str>) -> ExtensionFailure {
    let code = DiagnosticCode::IncludeBadPath;
    DiagnosticError::new(LocatedDiagnostic::new(
        Code::Knobly(code),
        describe(code, detail),
        place,
        via,
    ))
    .into()
}

fn bad_value(value: &ExpandedValue) -> ExtensionFailure {
    let (place, via) = handles_locate(value.origin());
    bad_path(place, via, Some(value.text()))
}

struct Include;

impl Extension for Include {
    fn directive(&self) -> String {
        "include".to_string()
    }

    fn specs(&self, use_: &ExtensionUse) -> Result<Vec<String>, ExtensionFailure> {
        let values = use_.values();
        let Some(path) = values.first() else {
            let origin = use_.origin();
            return Err(bad_path(
                origin.place().clone(),
                origin.via().to_vec(),
                None,
            ));
        };
        if path.kind() != ValueKind::String {
            return Err(bad_value(path));
        }
        if let Some(second) = values.get(1) {
            return Err(bad_value(second));
        }
        Ok(vec![path.string().map_err(ExtensionFailure::Error)?])
    }
}

/// The include extension (spec 5.1): `@include "path or glob";` splices in the top-level statements of the files
/// the path names, resolved from the line's file.
pub fn include() -> Arc<dyn Extension> {
    Arc::new(Include)
}
