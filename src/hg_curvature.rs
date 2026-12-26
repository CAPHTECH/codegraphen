//! Disposable BoDD Phase B implementation stub for [`crate::topo_v018_spec::CurvatureAnalyzer`].
//!
//! Phase A Hole stub only: contains zero implementation logic until Phase B regeneration.

use crate::topo_v018_spec::{
    CurvatureAnalyzer, CurvatureRequest, CurvatureTopologyData, TopoV018Error,
};

/// Default Forman-Ricci and bounded Ollivier-Ricci curvature analyzer.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCurvatureAnalyzer;

impl CurvatureAnalyzer for DefaultCurvatureAnalyzer {
    fn analyze_curvature(
        &self,
        _req: &CurvatureRequest,
    ) -> Result<CurvatureTopologyData, TopoV018Error> {
        todo!("PHASE_B_HOLE: implement CurvatureAnalyzer against topo_v018_spec")
    }
}
