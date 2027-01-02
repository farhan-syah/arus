//! Hydraulic simulation adapter over `hydr`.
//!
//! Keeps `hydr` and `numr` types behind the ARUS adapter boundary while exposing
//! checked capabilities, CPU `F64` execution, exact binary checkpoints, coupled
//! surface-channel execution, manifest-driven specs, and demonstrations.

pub mod basin_flow_graph;
pub mod capabilities;
pub mod catchment_hydrology;
pub mod codec;
pub mod coupled;
pub mod coupled_spec;
pub mod coupling;
pub mod demo;
pub mod drainage;
pub mod forecast_runner;
pub mod frames;
pub mod gauge_match;
pub mod hand;
pub mod land_cover;
pub mod pipes;
pub mod planner;
pub mod pools;
pub mod reach_extract;
pub mod river_atlas;
pub mod river_network;
pub mod river_reach;
pub mod runtime;
pub mod spec;
pub mod stability_lab;
pub mod state_assimilation;
pub mod subgrid;
pub mod surface;
pub mod surface_f32;
pub mod terrain;
pub mod watershed_catalog;

pub use basin_flow_graph::{
    AtlasTerrainManifest, BASIN_FLOW_GRAPH_SCHEMA_VERSION, BasinExtractionInput, BasinFlowBasin,
    BasinFlowGauge, BasinFlowGraph, BasinFlowGraphBuildConfig, BasinFlowIndex, BasinFlowReach,
    BasinSnapResult, CatchmentRainCsrFile, CatchmentRainOperator, CoverageBbox, CsrRainEvaluation,
    DEFAULT_TIDAL_ELEV_THRESHOLD_M, DEFAULT_TILE_DEG, DownstreamChainNode, DownstreamTraceResult,
    DrainageDestination, GraphTerminal, GridGeoTransform, HydraulicBoundary, HydraulicTravelWindow,
    ManifestDigestEntry, NEAR_DIVIDE_THRESHOLD_KM, RainEncoding, RainGridSpec, TerminalKind,
    TerrainCoverage, TileReachEntry, UpstreamRainAggregation, WeatherGridSpec,
    build_basin_flow_graph, decode_rain_u8, encode_rain_u8,
};
pub use capabilities::{all_component_capabilities, check_surface_admission, surface_capabilities};
pub use codec::{decode_snapshot, encode_snapshot, package_from_bytes};
pub use coupled::{
    BankExchangeSummary, CoupledSurfaceChannelEngine, ExchangeRegime, RiverAquiferEngine,
    RiverAquiferExchangeSummary, RiverAquiferLinkSpec,
};
pub use coupled_spec::{
    BankLinkSpec, ChannelReachSpec, CoupledRunReport, CoupledRunSpec, RectangularChannelCellSpec,
};
pub use coupling::{EntryCell, InflowCouplingSpec, distribute_inflow_hydrograph_q};
pub use demo::{
    ClosedBasinDemoReport, NativeWorkerDemoReport, run_closed_basin_demo, run_native_worker_demo,
};
pub use drainage::{
    DrainageControlSpec, DrainageSurchargeSpec, SwmmDrainageCheckReport, SwmmDrainageEngine,
    SwmmDrainageSpec,
};
pub use forecast_runner::{
    CatchmentUnitCheckpoint, CatchmentUnitConfig, CoastalHydrologyInput, CoastalReachRoutingSpec,
    CoastalRoutingReport, CoastalRoutingSpec, ForecastCheckpoint, ForecastRunReport,
    ForecastRunSpec, HydrologyRefInput, HydrologyRefOutput, TributaryRoutingSpec,
    run_coastal_routing, run_forecast_spec, run_hydrology_ref,
};
pub use frames::{
    EnvelopeSummary, FRAME_STREAM_MAGIC, FrameCaptureConfig, FrameSeries, GridFrame, GridMetadata,
    VELOCITY_DRY_CUTOFF_M,
};
pub use pipes::{
    NativePipeEngine, NativePipeRunReport, NativePipeRunSpec, PipeConduitRunSpec,
    PipeConduitSummary, PipeLateralInflowSpec, PipeNodeKindSpec, PipeNodeRunSpec, PipeNodeSummary,
    PipeOutfallSpec, PipeSectionSpec,
};
pub use planner::ExecutionPlanner;
pub use pools::{
    CoupledPoolsEngine, CulvertBarrelSpec, LevelPoolSpec, PoolFinalState, PoolKnotSpec,
    PoolStructureRunReport, PoolStructureRunSpec, PoolStructureSpec, PumpKnotSpec,
    StructureLawSpec, StructureTransferSummary,
};
pub use gauge_match::{
    GaugeDescriptor, GaugeMatch, GaugeSnapOverride, GaugeStageEvaluation, MatchQuality,
    apply_gauge_snap_overrides, evaluate_gauge_stage, match_gauges_to_catchment_network,
    match_gauges_to_network,
};
pub use hand::{
    HandGrid, compute_hand_grid, project_overbank_to_hand, project_overbank_to_hand_connected,
};
pub use land_cover::{
    LandCoverClass, MM_PER_HR_TO_M_PER_S, UrbanHydraulicsGrid, derive_urban_hydraulics,
};
pub use reach_extract::{
    ChannelGeometryOverride, ExtractedBranch, ExtractedJunction, ExtractedMainstem,
    ExtractedReachCell, ExtractedRiverNetwork, GeometrySourceTier, HydraulicGeometryConfig,
    aggregate_thalweg_from_fine_dem, extract_mainstem_reach, extract_river_network,
};
pub use river_atlas::{
    AquiferCellMapping, AtlasCrossSection, AtlasGaugeSnap, AtlasNetworkCompileConfig, AtlasNode,
    AtlasNodeKind, AtlasReach, AtlasValidationReport, BankExchange, BankExchangeRequest,
    BankInterface, BankLink, BankOvertopInterface, BankSide, ChannelOwnershipCell,
    ChannelOwnershipGrid, CompiledAtlasBranch, CompiledAtlasCell, CorridorInundationResult,
    CrossSectionHydraulics, DEFAULT_BANK_WEIR_CD, GeometricOwnershipGrid, GeometryProvenance,
    GeometryUncertainty, HydraulicOwnership, HydraulicOwnershipGrid, OverlapDiagnostic,
    OwnershipReconciliationReport, RIVER_ATLAS_SCHEMA_VERSION, ReachClass, ReachSpatialMapping,
    RiverAtlas, SectionGeometry, StageHydraulicsCurve, SurfaceGridMapping,
    build_stage_hydraulics_curve, check_water_volume_conservation, compile_atlas_to_reach_specs,
    compute_bank_exchange, compute_bank_exchange_batch, compute_geometric_channel_ownership,
    compute_geometric_ownership_bitset, derive_section_geometry, derive_section_geometry_clamped,
    reconcile_basin_ownership, reconcile_basin_ownership_detailed,
    reconcile_geometric_ownership_bitsets, reconstruct_corridor_inundation,
    reconstruct_corridor_screening_buffer, reconstruct_cross_section_depth,
    reconstruct_cross_section_hydraulics, validate_river_atlas,
};
pub use river_network::{
    BranchCellHydrograph, BranchOutput, BranchReleaseSpec, BranchStageAnchor,
    DonorBudgetAllocation, FloodplainHotspot, NetworkBankInterfaceSpec, RiverNetworkCheckpoint,
    RiverNetworkReport, RiverNetworkSpec, SurfaceFrameSnapshot, SystemWaterBalance,
    allocate_shared_donor_budget, cap_signed_withdrawal_against_storage, run_river_network,
    run_river_network_cancellable,
};
pub use river_reach::{
    ReachCellOutput, ReachCellSpec, RiverReachAquiferReport, RiverReachAquiferSpec,
    run_river_aquifer_reach,
};
pub use spec::{
    BaseflowSpec, BoundaryAxisSpec, BoundaryFaceSpec, BoundaryForcingSpec, CoastalForcingSpec,
    GroundwaterSpec, LandSpec, ProbeSpec, RainIntervalSpec, RootZoneSpec, SurfacePhysicsOverrides,
    SurfaceRunSpec, spin_up_groundwater,
};
pub use stability_lab::{
    ComponentExchangeRecord, ComponentMassSnapshot, ComponentReconciliationResult,
    GRAVITY_M_PER_S2, HydraulicFailureDiagnostic, StabilityDiagnosticsSummary,
    compute_cfl_and_froude, reconcile_component_mass,
};
pub use state_assimilation::{
    AssimilationMethod, CellCorrectionDiagnostic, ConstraintRejectionReason,
    GaugeAssimilationResult, RelativeStageAssimilationReport, RelativeStageAssimilationSpec,
    RelativeStageConstraint, StageObservation, TelemetryQcConfig, TelemetryQcFlag,
    TelemetryQcReason, TimedStage, hydraulic_network_distances, qc_stage_series,
    run_relative_stage_assimilation, trapezoidal_cell_volume_m3, trapezoidal_depth_from_volume_m,
};
pub use hydr::solver::CoastalForcing;
pub use subgrid::{SubgridFieldProjection, SubgridTerrainAdapter};
pub use surface::{
    BedUpdateDiagnostics, BreachMode, LocationProbe, PrescribedBreachSchedule, ProbeSample,
    SurfaceEngine, check_volume_conservation, domain_from_terrain,
};
pub use surface_f32::{SpatialOrderSpec, SurfaceEngineF32, SurfaceF32RunReport, SurfaceF32RunSpec};
pub use watershed_catalog::{
    BatchNetworkJob, BatchNetworkResult, CatchmentSpec, WatershedCatalog, build_catchment_mask,
    point_in_polygon, run_network_batch_parallel,
};
