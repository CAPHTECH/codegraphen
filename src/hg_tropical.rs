//! Disposable BoDD Phase B implementation stub for [`crate::topo_v018_spec::TropicalAnalyzer`].
//!
//! Phase A Hole stub only: contains zero implementation logic until Phase B regeneration.

use crate::topo_v018_spec::{
    TopoV018Error, TropicalAnalyzer, TropicalRequest, TropicalTopologyData,
};

/// Default max-plus tropical DAG critical-path and cyclic Karp max-cycle-mean analyzer.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultTropicalAnalyzer;

impl TropicalAnalyzer for DefaultTropicalAnalyzer {
    fn analyze_tropical(
        &self,
        _req: &TropicalRequest,
    ) -> Result<TropicalTopologyData, TopoV018Error> {
        todo!("PHASE_B_HOLE: implement TropicalAnalyzer against topo_v018_spec")
    }
}
