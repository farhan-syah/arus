//! Full-screen 3D Flood Simulation Studio (Dioxus 0.7 SSR shell + vendored MapLibre GL JS v5 + self-hosted fonts).

use dioxus::prelude::*;

use crate::view::Locale;

/// Vendored MapLibre GL JS v5 bundle served offline at `/assets/maplibre-gl.js`.
pub const MAPLIBRE_JS: &str = include_str!("../assets/maplibre-gl.js");
/// Vendored MapLibre GL JS v5 stylesheet served offline at `/assets/maplibre-gl.css`.
pub const MAPLIBRE_CSS: &str = include_str!("../assets/maplibre-gl.css");
/// ARUS Studio client controller served at `/assets/studio.js`.
pub const STUDIO_JS: &str = include_str!("../assets/studio.js");
/// ARUS Browser WebGPU / WASM CPU simulation Web Worker served at `/assets/sim-worker.js`.
pub const SIM_WORKER_JS: &str = include_str!("../assets/sim-worker.js");
/// ARUS Studio stylesheet served at `/assets/studio.css`.
pub const STUDIO_CSS: &str = include_str!("../assets/studio.css");

/// Embedded Studio ES module assets served at `/assets/studio/{*file}` with zero runtime filesystem dependency.
#[must_use]
pub fn studio_module_asset(path: &str) -> Option<(&'static str, &'static str)> {
    match path.trim_start_matches('/') {
        "core/events.js" => Some((
            "application/javascript; charset=utf-8",
            include_str!("../assets/studio/core/events.js"),
        )),
        "core/selection.js" => Some((
            "application/javascript; charset=utf-8",
            include_str!("../assets/studio/core/selection.js"),
        )),
        "core/capabilities.js" => Some((
            "application/javascript; charset=utf-8",
            include_str!("../assets/studio/core/capabilities.js"),
        )),
        "core/history.js" => Some((
            "application/javascript; charset=utf-8",
            include_str!("../assets/studio/core/history.js"),
        )),
        "state/slots.js" => Some((
            "application/javascript; charset=utf-8",
            include_str!("../assets/studio/state/slots.js"),
        )),
        "render/webgl-flood.js" => Some((
            "application/javascript; charset=utf-8",
            include_str!("../assets/studio/render/webgl-flood.js"),
        )),
        _ => None,
    }
}

/// Self-hosted Inter (400/500/600) and JetBrains Mono (400/500) Latin woff2 fonts.
pub const FONT_INTER_400: &[u8] = include_bytes!("../assets/fonts/inter-400.woff2");
pub const FONT_INTER_500: &[u8] = include_bytes!("../assets/fonts/inter-500.woff2");
pub const FONT_INTER_600: &[u8] = include_bytes!("../assets/fonts/inter-600.woff2");
pub const FONT_JBMONO_400: &[u8] = include_bytes!("../assets/fonts/jbmono-400.woff2");
pub const FONT_JBMONO_500: &[u8] = include_bytes!("../assets/fonts/jbmono-500.woff2");

#[component]
fn StudioShell() -> Element {
    rsx! {
        div { id: "map" }

        // Top Floating Navigation Bar
        header { class: "hud topbar",
            div { class: "top-left",
                div { class: "brand",
                    span { class: "brand-mark", "A" }
                    span { class: "brand-name", "ARUS" }
                }
                div { class: "search-wrap",
                    select { id: "preset-select", class: "search-select", title: "Jump to basin" }
                    div { class: "search-input-wrap",
                        input {
                            id: "coord-search",
                            class: "search-input",
                            r#type: "text",
                            autocomplete: "off",
                            placeholder: "Search place or lat, lon",
                        }
                        div { id: "search-results", class: "hud search-results hidden", role: "listbox" }
                    }
                    button { id: "btn-save-view", class: "btn btn-xs", title: "Save current map view as a custom location", "Save View" }
                    div { class: "alerts-wrap",
                        button { id: "btn-alerts", class: "btn btn-xs alert-btn none", title: "Active flood alerts within monitored coverage",
                            svg {
                                class: "alert-tri",
                                width: "13",
                                height: "13",
                                view_box: "0 0 24 24",
                                fill: "none",
                                stroke: "currentColor",
                                stroke_width: "2.3",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                                "aria-hidden": "true",
                                path { d: "M10.29 3.86L1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z" }
                                line { x1: "12", y1: "9", x2: "12", y2: "13" }
                                line { x1: "12", y1: "17", x2: "12.01", y2: "17" }
                            }
                            span { id: "alerts-badge", "0" }
                        }
                        div { id: "alerts-dropdown", class: "hud alerts-dropdown hidden",
                            div { class: "alerts-dd-head",
                                span { id: "alerts-dd-title", "Active Flood Alerts" }
                                span { id: "alerts-dd-sub", class: "alerts-dd-sub", "Loading…" }
                            }
                            div { id: "alerts-dd-list", class: "alerts-dd-list",
                                div { class: "alerts-dd-empty", "Checking active flood alerts…" }
                            }
                        }
                    }
                    button { id: "btn-mobile-menu", class: "btn btn-icon mobile-only", title: "Menu", "aria-label": "Toggle menu",
                        svg {
                            width: "16",
                            height: "16",
                            view_box: "0 0 24 24",
                            fill: "none",
                            stroke: "currentColor",
                            stroke_width: "2.2",
                            stroke_linecap: "round",
                            "aria-hidden": "true",
                            line { x1: "3", y1: "6", x2: "21", y2: "6" }
                            line { x1: "3", y1: "12", x2: "21", y2: "12" }
                            line { x1: "3", y1: "18", x2: "21", y2: "18" }
                        }
                    }
                }
            }
            div { class: "top-actions",
                div { id: "profile-tabs", class: "seg-group",
                    button { class: "seg-btn active", "data-profile": "public", title: "Current active flood view (t = 0) and forecast", "Live" }
                    button { class: "seg-btn", "data-profile": "researcher", title: "What-if simulation studio, interventions, and GIS exports", "Simulate" }
                }
                button { id: "btn-open-layers", class: "btn", title: "Map layers, display, and units", "Layers & View" }
                button { id: "btn-share", class: "btn", title: "Copy shareable link (Live view or Simulation scenario)", "Share" }
                button { id: "btn-sources", class: "btn", "Sources" }
                button { id: "btn-about", class: "btn", title: "About ARUS, disclaimer, self-hosting, and feedback", "About" }
                button { id: "btn-snap", class: "btn", title: "Save PNG snapshot", "PNG" }
                button { id: "btn-rec", class: "btn", title: "Record video locally in your browser", "Rec" }
                button { id: "btn-app-settings", class: "btn btn-icon", title: "Settings & Manage Locations", "aria-label": "Settings",
                    svg {
                        width: "15",
                        height: "15",
                        view_box: "0 0 24 24",
                        fill: "none",
                        stroke: "currentColor",
                        stroke_width: "2",
                        stroke_linecap: "round",
                        stroke_linejoin: "round",
                        "aria-hidden": "true",
                        circle { cx: "12", cy: "12", r: "3" }
                        path { d: "M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" }
                    }
                }
            }
        }
        div { id: "director-caption", class: "hud director-caption hidden" }
        div { id: "focus-chip", class: "hud focus-chip hidden",
            span { id: "focus-chip-text", "Focus" }
            button { id: "btn-focus-clear", class: "btn btn-xs", "aria-label": "Clear boundary focus", "×" }
        }
        div { id: "tool-hud", class: "hud tool-hud hidden", role: "status", "aria-live": "polite",
            span { class: "tool-hud-dot", "aria-hidden": "true" }
            span { id: "tool-hud-title", class: "tool-hud-title", "" }
            span { class: "tool-hud-sep", "aria-hidden": "true", "·" }
            span { id: "tool-hud-hint", class: "tool-hud-hint", "" }
            button { id: "btn-tool-hud-done", class: "btn btn-xs tool-hud-done", r#type: "button", "Done (Esc)" }
        }
        div { class: "mobile-dock mobile-only",
            button { id: "btn-mob-tools", class: "hud mob-pill", title: "Toggle Simulation Workbench", "Tools ▾" }
            button { id: "btn-mob-summary", class: "hud mob-pill", title: "Toggle Flood Outlook & Index",
                span { id: "mob-sum-dot", class: "mob-dot low" }
                span { id: "mob-sum-text", "Flood Summary ▾" }
            }
            button { id: "btn-mob-layers", class: "hud mob-pill", title: "Toggle Map Layers & Legend", "Layers ▾" }
        }
        div { id: "sim-progress", class: "sim-overlay hidden", role: "status", "aria-live": "polite",
            div { class: "hud sim-overlay-card",
                div { class: "sim-overlay-head",
                    div { class: "sim-overlay-title-row",
                        span { class: "sim-spinner sim-spinner-lg" }
                        strong { "Running Simulation" }
                    }
                    div { class: "sim-overlay-meta",
                        span { id: "sim-prog-pct", class: "sim-prog-pct", "" }
                        span { id: "sim-elapsed", class: "sim-elapsed", "00:00.0" }
                    }
                }
                div { id: "sim-progress-text", class: "sim-overlay-sub", "Preparing scenario…" }
                div { class: "sim-prog-track",
                    div { id: "sim-prog-fill", class: "sim-prog-fill indeterminate" }
                }
                div { class: "sim-stepper",
                    div { id: "sim-step-0", class: "sim-step active", "1. Terrain DEM" }
                    div { id: "sim-step-1", class: "sim-step", "2. Rainfall & Tide" }
                    div { id: "sim-step-2", class: "sim-step", "3. 2D Solver" }
                    div { id: "sim-step-3", class: "sim-step", "4. Rendering" }
                }
                div { class: "sim-overlay-foot",
                    span { class: "sim-overlay-note", "Esc to cancel · Draft edits preserved" }
                    button { id: "btn-sim-abort", class: "btn btn-xs sim-abort-btn", r#type: "button", "Cancel" }
                }
            }
        }
        div { id: "toast-bar", class: "hud toast-bar hidden", role: "alert", "aria-live": "assertive",
            span { id: "toast-text", "" }
            button { id: "btn-toast-retry", class: "btn btn-xs hidden", "Retry" }
            button { id: "btn-toast-close", class: "btn btn-xs", "aria-label": "Dismiss", "✕" }
        }
        div { class: "left-stack",
            section { id: "public-outlook", class: "hud public-outlook hidden",
                div { class: "po-head",
                    span { id: "po-title", class: "po-title", "Flood Outlook" }
                    span { id: "po-risk", class: "po-risk moderate", "MODERATE" }
                }
                div { id: "po-summary", class: "po-summary" }
                div { id: "po-hotspots", class: "po-hotspots" }
                div { id: "po-foot", class: "po-foot", "Screening forecast · Check official local warnings" }
            }

            // Live Per-Frame Area Flood Gauge (relative to calculated boundary)
            section { id: "live-metrics", class: "hud live-metrics hidden",
                div { class: "lm-head",
                    span { class: "lm-title", "Area Flood Index" }
                    div { class: "lm-head-right",
                        span { id: "lm-trend", class: "lm-trend", "" }
                        span { id: "lm-badge", class: "lm-badge low", "LOW" }
                    }
                }
                div { class: "lm-bar-wrap",
                    div { class: "lm-bar" }
                    div { id: "lm-marker", class: "lm-marker" }
                }
                div { class: "lm-bar-labels",
                    span { "Low" }
                    span { "Mod" }
                    span { "High" }
                    span { "Danger" }
                }
                div { class: "lm-grid",
                    div { class: "lm-cell",
                        span { class: "lm-k", "Avg Depth" }
                        strong { id: "lm-avg", class: "lm-v", "0.00 m" }
                    }
                    div { class: "lm-cell",
                        span { class: "lm-k", "Peak Depth" }
                        strong { id: "lm-peak", class: "lm-v", "0.00 m" }
                    }
                    div { class: "lm-cell",
                        span { class: "lm-k", "Flooded Area" }
                        strong { id: "lm-pct", class: "lm-v", "0%" }
                    }
                    div { class: "lm-cell",
                        span { class: "lm-k", "Flooded Extent" }
                        strong { id: "lm-stagnant", class: "lm-v", "0.0 km²" }
                    }
                    div { class: "lm-cell lm-cell-wide",
                        span { class: "lm-k", "Avg Rainfall" }
                        strong { id: "lm-rain", class: "lm-v", "0.0 mm/hr" }
                    }
                }
            }
        }

        // Left Scenario & Tools Drawer (Phase-Gated: Draft Setup vs Results Inspection)
        aside { id: "drawer", class: "hud drawer",
            div { class: "sec-head drawer-top-head",
                span { id: "sim-phase-badge", class: "sim-phase-badge draft", "Draft Setup" }
                button { id: "btn-saved-sims", class: "btn btn-xs", title: "Open Simulation Directory (saved runs & configs)", "Runs (0)" }
            }

            div { id: "sim-phase-draft", class: "sim-phase-pane",
                div { class: "sim-summary-card",
                    div { id: "sim-draft-summary", class: "sim-summary-text", "2d Forecast · Live t=0 · Drain 50%" }
                    button { id: "btn-open-sim", class: "btn btn-xs", r#type: "button", title: "Configure rainfall, horizon, drainage, and physics", "Parameters…" }
                }
                div { class: "sim-fidelity-row",
                    div { class: "sim-fidelity-head",
                        span { class: "field-label", "Fidelity Preset" }
                        select { id: "sim-fidelity-preset", class: "ctl-select ctl-select-xs", title: "Simulation grid resolution preset",
                            option { value: "rapid", "Rapid (64×56)" }
                            option { value: "balanced", selected: true, "Balanced (128×128)" }
                            option { value: "detailed", "Detailed (256×256 · WebGPU)" }
                        }
                    }
                    div { id: "sim-fidelity-note", class: "sim-fidelity-note", "Balanced (128×128) · WebGPU default" }
                }
                div { class: "sec-head",
                    span { class: "sec-title", "Pre-Sim Setup Tools" }
                    label { class: "upload-link", r#for: "file-asc", "Upload .ASC" }
                    input { id: "file-asc", r#type: "file", accept: ".asc,.txt", style: "display:none;" }
                }
                div { class: "tool-grid",
                    button { class: "btn tool-btn", "data-tool": "pick", title: "Click anywhere on the map to recenter the simulation domain",
                        svg { class: "tool-ico", width: "14", height: "14", view_box: "0 0 24 24", fill: "none", stroke: "currentColor", stroke_width: "2", stroke_linecap: "round", stroke_linejoin: "round", "aria-hidden": "true",
                            circle { cx: "12", cy: "12", r: "7" }
                            line { x1: "12", y1: "2", x2: "12", y2: "6" }
                            line { x1: "12", y1: "18", x2: "12", y2: "22" }
                            line { x1: "2", y1: "12", x2: "6", y2: "12" }
                            line { x1: "18", y1: "12", x2: "22", y2: "12" }
                        }
                        span { "Pick Basin" }
                    }
                    button { class: "btn tool-btn", "data-tool": "floodpin", title: "Drop observed ground-report flood depth pin to seed initial water",
                        svg { class: "tool-ico", width: "14", height: "14", view_box: "0 0 24 24", fill: "none", stroke: "currentColor", stroke_width: "2", stroke_linecap: "round", stroke_linejoin: "round", "aria-hidden": "true",
                            path { d: "M12 22s7-6.2 7-12a7 7 0 1 0-14 0c0 5.8 7 12 7 12z" }
                            circle { cx: "12", cy: "10", r: "2.5" }
                        }
                        span { "Flood Pin" }
                    }
                    button { class: "btn tool-btn", "data-tool": "bund", title: "Click points along a riverbank to draw a continuous levee bund",
                        svg { class: "tool-ico", width: "14", height: "14", view_box: "0 0 24 24", fill: "none", stroke: "currentColor", stroke_width: "2", stroke_linecap: "round", stroke_linejoin: "round", "aria-hidden": "true",
                            path { d: "M3 17l5-7 6 4 7-9" }
                            circle { cx: "3", cy: "17", r: "2" }
                            circle { cx: "8", cy: "10", r: "2" }
                            circle { cx: "14", cy: "14", r: "2" }
                            circle { cx: "21", cy: "5", r: "2" }
                        }
                        span { "Bund Line" }
                    }
                    button { class: "btn tool-btn", "data-tool": "pond", title: "Click inside the dashed domain to excavate a -0.8m detention pond",
                        svg { class: "tool-ico", width: "14", height: "14", view_box: "0 0 24 24", fill: "none", stroke: "currentColor", stroke_width: "2", stroke_linecap: "round", stroke_linejoin: "round", "aria-hidden": "true",
                            path { d: "M2 12c2 0 2-2 4-2s2 2 4 2 2-2 4-2 2 2 4 2 2-2 4-2" }
                            path { d: "M3 17c2.5 2 5.5 3 9 3s6.5-1 9-3" }
                        }
                        span { "Pond -0.8m" }
                    }
                }

                div { id: "floodpin-bar", class: "intervention-bar hidden",
                    span { "Pins: " strong { id: "fp-count", "0" } }
                    div { class: "iv-actions",
                        select { id: "fp-depth", class: "ctl-select ctl-select-xs", title: "Observed water depth for next pin",
                            option { value: "0.2", "0.2m Ankle" }
                            option { value: "0.5", selected: true, "0.5m Knee" }
                            option { value: "1.0", "1.0m Waist" }
                            option { value: "1.5", "1.5m Chest" }
                        }
                        button { id: "btn-fp-clear", class: "btn btn-xs", "Clear" }
                    }
                }

                div { id: "intervention-bar", class: "intervention-bar hidden",
                    span { "Edits: " strong { id: "iv-count", "0 cells" } }
                    div { class: "iv-actions",
                        select { id: "bund-height", class: "ctl-select ctl-select-xs", title: "Bund crest height above terrain",
                            option { value: "0.8", "+0.8m" }
                            option { value: "1.5", "+1.5m" }
                            option { value: "2.0", selected: true, "+2.0m" }
                            option { value: "2.5", "+2.5m" }
                        }
                        button { id: "btn-iv-breach", class: "btn btn-xs", title: "Punch a breach gap in the middle of the bund to compare Intact vs Destroyed", "Breach" }
                        button { id: "btn-iv-undo", class: "btn btn-xs", "Undo" }
                        button { id: "btn-iv-clear", class: "btn btn-xs", "Clear" }
                    }
                }

                div { id: "scenario-objects-wrap", class: "scenario-objects hidden",
                    div { class: "sec-head",
                        span { class: "sec-title", "Scenario Objects" }
                        span { id: "scenario-objects-count", class: "field-val", "0" }
                    }
                    div { id: "scenario-objects-list", class: "scenario-objects-list" }
                }

                div { class: "cta-stack",
                    button { id: "btn-run", class: "btn primary", "Run Simulation" }
                    button { id: "btn-storm-test", class: "btn", title: "Run a 100-yr design thunderstorm (220 mm/hr) to stress-test drainage or levees", "Test 100-yr Storm" }
                    button { id: "btn-compare", class: "btn compare hidden", disabled: true, "Compare vs Baseline" }
                }

                div { id: "nwp-section", class: "nwp-section",
                    div { class: "divider" }

                    div { class: "sec-head",
                        span { class: "sec-title", "Multi-Model NWP" }
                        button { id: "btn-nwp", class: "btn btn-xs", "Fetch Live" }
                    }
                    div { id: "nwp-card", class: "nwp-card hidden",
                        div { class: "nwp-head",
                            span { id: "nwp-agree", class: "nwp-badge", "Agreement" }
                            button { id: "btn-nwp-apply", class: "upload-link", "Apply Peak" }
                        }
                        div { id: "nwp-rows", class: "nwp-rows" }
                    }
                }
            }

            div { id: "sim-phase-results", class: "sim-phase-pane hidden",
                div { id: "sim-result-meta", class: "sim-result-meta", "Completed simulation" }
                details { id: "sim-provenance-box", class: "sim-provenance",
                    summary { class: "sim-provenance-summary", "Model Information / Provenance" }
                    div { id: "sim-provenance-body", class: "sim-provenance-body", "No run provenance loaded." }
                }
                div { class: "sec-head",
                    span { class: "sec-title", "Inspect Results" }
                }
                div { class: "tool-grid",
                    button { class: "btn tool-btn", "data-tool": "inspect", title: "Click any cell on the map to plot its flood hydrograph",
                        svg { class: "tool-ico", width: "14", height: "14", view_box: "0 0 24 24", fill: "none", stroke: "currentColor", stroke_width: "2", stroke_linecap: "round", stroke_linejoin: "round", "aria-hidden": "true",
                            polyline { points: "22 12 18 12 15 20 9 4 6 12 2 12" }
                        }
                        span { "Inspect Cell" }
                    }
                    button { class: "btn tool-btn", "data-tool": "xsection", title: "Click Point A then Point B on the map to plot a terrain & water profile",
                        svg { class: "tool-ico", width: "14", height: "14", view_box: "0 0 24 24", fill: "none", stroke: "currentColor", stroke_width: "2", stroke_linecap: "round", stroke_linejoin: "round", "aria-hidden": "true",
                            circle { cx: "5", cy: "17", r: "2.5" }
                            circle { cx: "19", cy: "7", r: "2.5" }
                            line { x1: "7.2", y1: "15.4", x2: "16.8", y2: "8.6" }
                        }
                        span { "Profile A–B" }
                    }
                }
                div { class: "sec-head",
                    span { class: "sec-title", "GIS Exports" }
                }
                div { class: "tool-grid",
                    button { id: "btn-export-asc", class: "btn", "Export .ASC" }
                    button { id: "btn-export-csv", class: "btn", "Export .CSV" }
                }
                div { class: "divider" }
                div { class: "cta-stack",
                    button { id: "btn-sim-fork", class: "btn primary", r#type: "button", title: "Clone this run's parameters and bunds into a new editable draft", "Fork & Edit as New Draft" }
                    button { id: "btn-sim-new", class: "btn", r#type: "button", title: "Start a clean draft at the current map view", "+ New Clean Draft" }
                }
            }
        }

        // On-Canvas Slide-Out Simulation Directory Drawer (Auto-Saved Immutable Runs)
        aside { id: "sim-dir-drawer", class: "hud sim-dir-drawer hidden", "aria-label": "Simulation Directory",
            div { class: "sec-head drawer-top-head",
                span { class: "sec-title", "Simulation Directory" }
                div { style: "display:flex;gap:5px;align-items:center",
                    button { id: "btn-dir-new", class: "btn btn-xs primary", r#type: "button", "+ New" }
                    button { id: "btn-dir-close", class: "btn btn-xs", r#type: "button", "aria-label": "Close Simulation Directory", "×" }
                }
            }
            div { class: "sim-dir-toolbar",
                div { class: "seg-group",
                    button { class: "seg-btn active", "data-dir-filter": "all", "All" }
                    button { class: "seg-btn", "data-dir-filter": "pinned", "Pinned ★" }
                }
                button { id: "btn-dir-save-draft", class: "btn btn-xs", r#type: "button", title: "Save current un-run draft setup", "Save Draft" }
            }
            div { id: "sim-dir-list", class: "sim-dir-list" }
            div { id: "sim-dir-summary", class: "sim-dir-summary", "0 runs · Auto-saved locally" }
        }

        // Top-Right Layer & Legend Card
        aside { class: "hud layer-panel",
            div { class: "sec-head",
                span { class: "sec-title", "Layers" }
                div { class: "layer-toggles",
                    button { id: "btn-env", class: "btn btn-xs", "Step" }
                    button { id: "btn-particles", class: "btn btn-xs active", "Flow" }
                }
            }
            div { class: "layer-tabs",
                button { class: "btn active", "data-layer": "depth", "Depth" }
                button { class: "btn", "data-layer": "velocity", "Velocity" }
                button { class: "btn", "data-layer": "hazard", "Hazard" }
                button { class: "btn", "data-layer": "arrival", "Arrival" }
                button { class: "btn hidden", "data-layer": "diff", "Δh Diff" }
            }
            div { id: "legend-bar", class: "legend-bar" }
            div { id: "legend-ticks", class: "legend-ticks" }
            div { id: "legend-note", class: "legend-note" }
            div { class: "layer-overlays",
                label { class: "ov-toggle",
                    input { id: "ov-shelters", r#type: "checkbox", checked: true }
                    span { class: "shelter-swatch" }
                    span { "Relief Centers" }
                    span { id: "ov-shelters-count", class: "ov-count", "" }
                }
                label { class: "ov-toggle",
                    input { id: "ov-flash-flood", r#type: "checkbox", checked: true }
                    span { class: "ffr-swatch" }
                    span { "Flash Flood Alerts" }
                    span { id: "ov-flash-flood-count", class: "ov-count", "" }
                }
                label { class: "ov-toggle",
                    input { id: "ov-weather", r#type: "checkbox", checked: true }
                    span { class: "weather-swatch" }
                    span { "Rain & Wind" }
                }
                label { class: "ov-toggle",
                    input { id: "ov-synoptic", r#type: "checkbox" }
                    span { class: "syn-swatch" }
                    span { "Storm Systems" }
                    span { id: "ov-synoptic-count", class: "ov-count", "" }
                }
                label { class: "ov-toggle",
                    input { id: "ov-river-channels", r#type: "checkbox" }
                    span { class: "ch-swatch" }
                    span { "Channel Widths" }
                }
                div { id: "weather-legend", class: "weather-legend",
                    div { class: "weather-bar" }
                    div { class: "legend-ticks",
                        span { "0" }
                        span { "0.2" }
                        span { "2" }
                        span { "5" }
                        span { "10+ mm/hr" }
                    }
                }
            }
        }

        // Public Click-Anywhere Site Flood Verdict Card
        section { id: "site-verdict", class: "hud site-verdict hidden",
            div { class: "inspector-head",
                div { class: "sv-title-wrap",
                    span { id: "sv-title", class: "inspector-title", "Site Flood Check" }
                    span { id: "sv-badge", class: "lm-badge low", "NO FLOODING" }
                }
                button { id: "btn-sv-close", class: "btn btn-xs", "aria-label": "Close site verdict", "✕" }
            }
            div { id: "sv-coords", class: "sv-coords", title: "Click to copy coordinates", "" }
            div { id: "sv-summary", class: "sv-summary", "" }
            div { id: "sv-stats", class: "mini-stats" }
            div { id: "sv-river-gauge", class: "sv-river-gauge hidden" }
            div { id: "sv-actions", class: "sv-actions",
                label { class: "sv-ffe",
                    span { class: "sv-ffe-lbl", "Floor height" }
                    input {
                        id: "sv-ffe-select",
                        class: "sv-ffe-slider",
                        r#type: "range",
                        min: "0",
                        max: "1.5",
                        step: "0.1",
                        value: "0",
                    }
                    span { id: "sv-ffe-val", class: "sv-ffe-val", "0.0 m" }
                }
                button { id: "btn-sv-raise", class: "btn primary btn-xs", "Test +0.8 m Pad" }
            }
        }

        // Floating Probe / Cross-Section / Diff Inspector
        section { id: "inspector", class: "hud inspector hidden",
            div { class: "inspector-head",
                span { id: "inspector-title", class: "inspector-title", "Inspector" }
                div { class: "iv-actions",
                    button { id: "btn-inspector-pin", class: "btn btn-xs", title: "Pin probe to compare multiple points", "Pin" }
                    button { id: "btn-inspector-close", class: "btn btn-xs", "aria-label": "Close inspector", "✕" }
                }
            }
            svg { id: "inspector-svg", class: "chart-svg", view_box: "0 0 340 124" }
            div { id: "inspector-stats", class: "mini-stats" }
        }

        // Bottom-Left Status & Cursor Telemetry Pill
        div { class: "hud status-pill",
            div { id: "honesty-pill", class: "honesty-inline", title: "Engine: Server · F64",
                span { class: "dot" }
                span { id: "honesty-text", "Loading DEM…" }
            }
            span { class: "pill-sep", "·" }
            span { id: "telemetry", class: "telemetry", "Hover map to inspect" }
        }

        // Bottom-Center Compact Playback Capsule
        footer { id: "timeline", class: "hud timeline",
            button { id: "btn-play", class: "btn btn-icon active", title: "Play / Pause", "❚❚" }
            div { class: "speed-ctl", title: "Playback speed (0.25x to 5x)",
                input { id: "speed-slider", class: "speed-slider", r#type: "range", min: "0.25", max: "5", step: "0.25", value: "1", "aria-label": "Playback speed" }
                span { id: "btn-speed", class: "speed-val", "1x" }
            }
            span { id: "time-readout", class: "time-readout", "+00:00 / 06:00" }
            div { class: "scrubber-wrap",
                svg { id: "timeline-rain-svg", class: "timeline-rain-svg", view_box: "0 0 200 18", preserve_aspect_ratio: "none", "aria-hidden": "true" }
                input { id: "scrubber", class: "scrubber", r#type: "range", min: "0", max: "47", value: "0" }
            }
        }

        // Adaptive Multi-Day / Interval Forecast Timeline
        footer { id: "forecast-bar", class: "forecast-bar hidden",
            div { class: "hud fb-playback",
                button { id: "fb-play", class: "btn btn-icon active", title: "Play / Pause", "aria-label": "Play or pause forecast", "▶" }
                div { class: "speed-ctl", title: "Playback speed (0.25x to 5x)",
                    input { id: "fb-speed-slider", class: "speed-slider", r#type: "range", min: "0.25", max: "5", step: "0.25", value: "1", "aria-label": "Forecast playback speed" }
                    span { id: "fb-speed", class: "speed-val", "1x" }
                }
            }
            div { class: "hud fb-card",
                div { class: "fb-callout-rail",
                    div { id: "fb-callout", class: "fb-callout", "Thu 26 · 08:00 MYT" }
                }
                div { id: "fb-track", class: "fb-track", role: "slider", "aria-label": "Forecast timeline",
                    div { id: "fb-past-shade", class: "fb-past-shade hidden" }
                    div { id: "fb-fill", class: "fb-fill" }
                    div { id: "fb-now-line", class: "fb-now-line hidden", title: "Current time" }
                }
                div { id: "fb-segments", class: "fb-segments" }
            }
        }

        // Data Sources Modal
        div { id: "sources-modal", class: "modal-backdrop hidden", role: "dialog", "aria-modal": "true",
            div { class: "hud modal-card",
                div { class: "inspector-head",
                    span { class: "inspector-title", "Public Data Sources & Coverage" }
                    button { id: "btn-sources-close", class: "btn btn-xs", "Close" }
                }
                div { id: "sources-grid", class: "sources-grid" }
            }
        }

        // Popup 1: Spacious Display & Layers Modal (Zero Solver Cost, Draft + Apply)
        div { id: "layers-modal", class: "modal-backdrop hidden", role: "dialog", "aria-modal": "true",
            div { class: "hud modal-card modal-wide",
                div { class: "inspector-head",
                    span { class: "inspector-title", "Display & Layers" }
                    button { id: "btn-layers-close", class: "btn btn-xs", "✕" }
                }
                div { class: "modal-grid-2",
                    div { class: "modal-sec",
                        div { class: "sec-title", "Map Layers" }
                        label { class: "toggle-row",
                            input { id: "opt-show-flood", r#type: "checkbox", checked: true }
                            span { "Flood overlay (depth / hazard / velocity)" }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-show-rivers", r#type: "checkbox", checked: true }
                            span { "Normal river channels" }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-show-boundary", r#type: "checkbox", checked: true }
                            span { "District / basin boundary & mask" }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-show-markers", r#type: "checkbox", checked: true }
                            span { "Hotspot & coastal tide markers" }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-show-particles", r#type: "checkbox", checked: true }
                            span { "Animated velocity streamlines" }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-is-3d", r#type: "checkbox", checked: true }
                            span { "3D tilted view" }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-show-labels", r#type: "checkbox", checked: true }
                            span { "Map place labels" }
                        }
                        div { class: "divider" }
                        div { class: "sec-title", "HUD & Units" }
                        div { class: "field",
                            span { class: "field-label", "Units" }
                            select { id: "opt-units", class: "ctl-select",
                                option { value: "metric", selected: true, "Metric (m, km²)" }
                                option { value: "imperial", "Imperial (ft, mi²)" }
                            }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-show-metrics", r#type: "checkbox", checked: true }
                            span { "Show Area Flood Index card" }
                        }
                        label { class: "toggle-row",
                            input { id: "opt-show-legend", r#type: "checkbox", checked: true }
                            span { "Show Layers & Legend card" }
                        }
                    }
                    div { class: "modal-sec",
                        div { class: "sec-title", "Appearance & Thresholds" }
                        div { class: "field",
                            span { class: "field-label", "Basemap" }
                            select { id: "opt-basemap", class: "ctl-select",
                                option { value: "topo", selected: true, "Topo (Light)" }
                                option { value: "sat", "Satellite" }
                                option { value: "dark", "Dark" }
                            }
                        }
                        div { class: "field",
                            span { class: "field-label", "Active Overlay" }
                            select { id: "opt-layer", class: "ctl-select",
                                option { value: "depth", selected: true, "Flood Depth (h)" }
                                option { value: "velocity", "Flow Velocity (|v|)" }
                                option { value: "hazard", "DEFRA FD2320 Hazard" }
                                option { value: "arrival", "Flood Arrival Time (ETA)" }
                                option { value: "diff", "Baseline vs Intervention (Δh)" }
                            }
                        }
                        div { class: "field",
                            div { class: "field-row",
                                span { class: "field-label", "Min Flood Cutoff" }
                                span { id: "val-cutoff", class: "field-val", "8 cm (Auto)" }
                            }
                            input { id: "opt-cutoff", r#type: "range", min: "0.05", max: "0.30", step: "0.01", value: "0.08" }
                        }
                        div { class: "field",
                            div { class: "field-row",
                                span { class: "field-label", "Flood Opacity" }
                                span { id: "val-flood-opacity", class: "field-val", "95%" }
                            }
                            input { id: "opt-flood-opacity", r#type: "range", min: "40", max: "100", step: "5", value: "95" }
                        }
                        div { class: "field",
                            div { class: "field-row",
                                span { class: "field-label", "River Line Opacity" }
                                span { id: "val-river-opacity", class: "field-val", "72%" }
                            }
                            input { id: "opt-river-opacity", r#type: "range", min: "20", max: "100", step: "4", value: "72" }
                        }
                    }
                }
                div { class: "modal-foot",
                    button { id: "btn-layers-reset", class: "btn", "Reset defaults" }
                    div { class: "modal-foot-right",
                        button { id: "btn-layers-cancel", class: "btn", "Cancel" }
                        button { id: "btn-layers-apply", class: "btn primary", "Apply" }
                    }
                }
            }
        }

        // Popup 2: Spacious Simulation Settings Modal (Live Forecast / Site Stress-Test / Physics)
        div { id: "sim-modal", class: "modal-backdrop hidden", role: "dialog", "aria-modal": "true",
            div { class: "hud modal-card modal-wide",
                div { class: "inspector-head",
                    span { class: "inspector-title", "Simulation Settings" }
                    button { id: "btn-sim-close", class: "btn btn-xs", "✕" }
                }
                div { class: "modal-tabs",
                    button { class: "seg-btn active", "data-sim-tab": "forecast", "Live Forecast" }
                    button { class: "seg-btn", "data-sim-tab": "stress", "Site Stress-Test" }
                    button { class: "seg-btn", "data-sim-tab": "physics", "Physics & Advanced" }
                }
                div { id: "sim-tab-forecast", class: "sim-tab-pane",
                    div { class: "modal-grid-2",
                        div { class: "modal-sec",
                            div { class: "sec-title", "Simulation Window & Initial State" }
                            div { class: "field",
                                span { class: "field-label", "Forecast Duration" }
                                select { id: "sim-horizon", class: "ctl-select",
                                    option { value: "6h", "6 Hours (Short-Term)" }
                                    option { value: "1d", "1 Day (24 Hours)" }
                                    option { value: "2d", selected: true, "2 Days (48 Hours)" }
                                    option { value: "3d", "3 Days (72 Hours)" }
                                    option { value: "5d", "5 Days (120 Hours)" }
                                    option { value: "15d", disabled: true, "Days 6–15 Ensemble (Server context)" }
                                }
                            }
                            div { class: "field",
                                span { class: "field-label", "Start From (Initial State)" }
                                select { id: "sim-start-mode", class: "ctl-select",
                                    option { value: "live", selected: true, "Current Live Data (14d Wet + Active Gauges)" }
                                    option { value: "dry", "Dry Ground (Start from 0)" }
                                }
                            }
                            div { class: "field",
                                span { class: "field-label", "Rain Sensitivity Multiplier" }
                                select { id: "sim-rain-mult", class: "ctl-select",
                                    option { value: "0.5", "0.5× (Drier)" }
                                    option { value: "1", selected: true, "1.0× (Forecast Baseline)" }
                                    option { value: "1.25", "1.25× (+25% Rain)" }
                                    option { value: "1.5", "1.5× (+50% Rain)" }
                                    option { value: "2", "2.0× (Double Rain)" }
                                }
                            }
                        }
                        div { class: "modal-sec",
                            div { class: "sec-title", "Server Context & MJO Regime" }
                            div { id: "sim-context-info", class: "context-box", "No regional server context loaded. Using custom/live studio parameters." }
                        }
                    }
                    div { class: "storm-sched-box",
                        div { class: "sec-head",
                            span { class: "sec-title", "Storm Schedule (Keyframes)" }
                            button { id: "btn-storm-stop-add", class: "btn btn-xs", r#type: "button", "+ Add Stop" }
                        }
                        div { class: "storm-preset-pills",
                            button { class: "btn btn-xs storm-preset-btn", r#type: "button", "data-storm-preset": "burst", "Dry → Burst → Drain" }
                            button { class: "btn btn-xs storm-preset-btn", r#type: "button", "data-storm-preset": "forecast-6h", "Forecast Rain (Next 6h)" }
                            button { class: "btn btn-xs storm-preset-btn", r#type: "button", "data-storm-preset": "storm-100yr", "100-yr Storm" }
                            button { class: "btn btn-xs storm-preset-btn", r#type: "button", "data-storm-preset": "off", "Clear Schedule" }
                        }
                        svg { id: "sim-hyeto-preview", class: "hyeto-preview-svg", view_box: "0 0 360 64", "aria-label": "Storm hyetograph preview" }
                        div { class: "storm-stops-head",
                            span { "Start (min)" }
                            span { "End (min)" }
                            span { "Rain (mm/hr)" }
                            span { "" }
                        }
                        div { id: "sim-storm-stops-list", class: "storm-stops-list" }
                    }
                }
                div { id: "sim-tab-stress", class: "sim-tab-pane hidden",
                    div { class: "modal-grid-2",
                        div { class: "modal-sec",
                            div { class: "sec-title", "Design Storm (1–5 Days)" }
                            div { class: "field",
                                span { class: "field-label", "Storm Preset" }
                                select { id: "sim-stress-preset", class: "ctl-select",
                                    option { value: "60", "Moderate Rain (60 mm/day)" }
                                    option { value: "150", selected: true, "Heavy Monsoon (150 mm/day)" }
                                    option { value: "300", "Extreme Event (300 mm/day)" }
                                    option { value: "custom", "Custom mm/day" }
                                }
                            }
                            div { class: "row-2",
                                div { class: "field",
                                    span { class: "field-label", "Daily Rain (mm/day)" }
                                    input { id: "sim-stress-mm-day", class: "ctl-select", r#type: "number", min: "10", max: "600", step: "10", value: "150" }
                                }
                                div { class: "field",
                                    span { class: "field-label", "Duration (1–5 days)" }
                                    select { id: "sim-stress-days", class: "ctl-select",
                                        option { value: "1", "1 Day (24 h)" }
                                        option { value: "2", "2 Days (48 h)" }
                                        option { value: "3", selected: true, "3 Days (72 h)" }
                                        option { value: "5", "5 Days (120 h)" }
                                    }
                                }
                            }
                        }
                        div { class: "modal-sec",
                            div { class: "sec-title", "Site / House Pad Elevation Test" }
                            div { class: "field",
                                span { class: "field-label", "Raise Site Pad (checks neighbor Δh impact)" }
                                select { id: "sim-stress-pad", class: "ctl-select",
                                    option { value: "0", selected: true, "None (existing ground)" }
                                    option { value: "0.5", "+0.5 m raised pad" }
                                    option { value: "0.8", "+0.8 m raised pad" }
                                    option { value: "1.2", "+1.2 m raised pad" }
                                }
                            }
                            div { class: "field",
                                span { class: "field-label", "Target Site Coordinate" }
                                div { class: "coord-well",
                                    span { id: "sim-stress-coord", class: "field-val", "Basin center" }
                                    button { id: "btn-stress-pick", class: "btn btn-xs", "Pick on map" }
                                }
                            }
                        }
                    }
                }
                div { id: "sim-tab-physics", class: "sim-tab-pane hidden",
                    div { class: "modal-grid-2",
                        div { class: "modal-sec",
                            div { class: "sec-title", "Composable Physics Toggles" }
                            label { class: "toggle-row",
                                input { id: "sim-enable-evap", r#type: "checkbox", checked: true }
                                span { "Evaporation (FAO-56 / 4.5 mm/day)" }
                            }
                            label { class: "toggle-row",
                                input { id: "sim-enable-drain", r#type: "checkbox", checked: true }
                                span { "Subsurface & storm drainage (3.0 mm/hr)" }
                            }
                            div { class: "field",
                                div { class: "row-2",
                                    span { class: "field-label", "Storm Drain Score" }
                                    span { id: "sim-storm-drain-val", class: "field-label", style: "text-align:right;font-weight:600;", "50% · Average" }
                                }
                                input { id: "sim-storm-drain", class: "ctl-range", r#type: "range", min: "0", max: "100", step: "5", value: "50" }
                                div { style: "display:flex;align-items:center;gap:6px;margin-top:4px;",
                                    label { class: "btn-ghost", r#for: "sim-storm-drain-file", style: "font-size:11px;padding:3px 7px;cursor:pointer;", "Upload Drain Grid (.json)" }
                                    input { id: "sim-storm-drain-file", r#type: "file", accept: ".json,application/json", style: "display:none;" }
                                    button { id: "sim-storm-drain-clear", class: "btn-ghost hidden", r#type: "button", style: "font-size:11px;padding:3px 7px;", "Clear" }
                                    span { id: "sim-storm-drain-status", class: "field-label", style: "font-size:11px;", "Baseline default" }
                                }
                            }
                            div { class: "field",
                                span { class: "field-label", "Urban Storm Drain (mm/hr)" }
                                input { id: "sim-urban-drain", class: "ctl-select", r#type: "number", min: "0", max: "200", step: "5", value: "0", placeholder: "0 = off" }
                            }
                            div { class: "field",
                                div { class: "row-2",
                                    span { class: "field-label", "Initial Playback Speed" }
                                    span { id: "sim-play-speed-val", class: "field-label", style: "text-align:right;font-weight:600;", "1x" }
                                }
                                input { id: "sim-play-speed", class: "ctl-range", r#type: "range", min: "0.25", max: "5", step: "0.25", value: "1" }
                            }
                            div { class: "field",
                                span { class: "field-label", "Coastal Tide-Lock" }
                                select { id: "sim-tide-mode", class: "ctl-select",
                                    option { value: "live", selected: true, "Live Hourly Tide" }
                                    option { value: "spring-high", "Spring High Tide (+2.2 m)" }
                                    option { value: "off", "Off (Free Coastal Outfall)" }
                                }
                            }
                            div { class: "field",
                                span { class: "field-label", "Compute Target" }
                                select { id: "sim-compute", class: "ctl-select",
                                    option { value: "auto", selected: true, "Auto (Browser WebGPU / WASM → Server F64)" }
                                    option { value: "server", "Server F64 Reference" }
                                }
                            }
                        }
                        div { class: "modal-sec",
                            div { class: "sec-title", "Researcher Hydraulics" }
                            div { class: "row-2",
                                div { class: "field",
                                    span { class: "field-label", "Rainfall (mm/hr)" }
                                    input { id: "sim-rain", class: "ctl-select", r#type: "number", min: "0", max: "1000", step: "10", value: "280" }
                                }
                                div { class: "field",
                                    span { class: "field-label", "Duration (s)" }
                                    input { id: "sim-dur", class: "ctl-select", r#type: "number", min: "10", max: "3600", step: "30", value: "360" }
                                }
                            }
                            div { class: "row-2",
                                div { class: "field",
                                    span { class: "field-label", "Hyetograph" }
                                    select { id: "sim-hyeto", class: "ctl-select",
                                        option { value: "peak-storm", selected: true, "Peak Storm" }
                                        option { value: "uniform", "Uniform" }
                                    }
                                }
                                div { class: "field",
                                    span { class: "field-label", "Surface Soil" }
                                    select { id: "sim-soil", class: "ctl-select",
                                        option { value: "impervious", selected: true, "Impervious" }
                                        option { value: "green-ampt", "Modified Green-Ampt" }
                                    }
                                }
                            }
                            div { class: "row-2",
                                div { class: "field",
                                    span { class: "field-label", "Boundary" }
                                    select { id: "sim-boundary", class: "ctl-select",
                                        option { value: "transmissive", selected: true, "Free Outfall" }
                                        option { value: "closed", "Closed Wall" }
                                    }
                                }
                                div { class: "field",
                                    span { class: "field-label", "Manning n" }
                                    input { id: "sim-manning", class: "ctl-select", r#type: "number", min: "0.015", max: "0.120", step: "0.005", value: "0.035" }
                                }
                            }
                            div { class: "field",
                                span { class: "field-label", "Coastal Wind Surge (m/s)" }
                                input { id: "sim-wind", class: "ctl-select", r#type: "number", min: "0", max: "30", step: "2", value: "0" }
                            }
                        }
                    }
                }
                div { class: "modal-foot",
                    button { id: "btn-sim-reset", class: "btn", "Reset defaults" }
                    div { class: "modal-foot-right",
                        button { id: "btn-sim-cancel", class: "btn", "Cancel" }
                        button { id: "btn-sim-apply", class: "btn", "Apply to Draft" }
                        button { id: "btn-sim-apply-run", class: "btn primary", "Apply & Run" }
                    }
                }
            }
        }
        // App Settings & Manage Locations Modal
        div { id: "app-settings-modal", class: "modal-backdrop hidden", role: "dialog", "aria-modal": "true",
            div { class: "hud modal-card", style: "max-width:640px;width:min(94vw,640px)",
                div { class: "inspector-head",
                    span { class: "inspector-title", "Settings" }
                    button { id: "btn-app-settings-close", class: "btn btn-xs", "aria-label": "Close", "×" }
                }
                div { class: "settings-tabs",
                    button { class: "seg-btn active", "data-settings-tab": "locations", "Manage Locations" }
                    button { class: "seg-btn", "data-settings-tab": "general", "General" }
                }
                div { id: "settings-pane-locations", class: "modal-body", style: "display:flex;flex-direction:column;gap:12px",
                    div { class: "loc-form",
                        div { class: "loc-form-row",
                            input { id: "loc-name", class: "ctl-select", r#type: "text", placeholder: "Location name (e.g. My Office)", style: "flex:1.4" }
                            select { id: "loc-kind", class: "ctl-select", style: "flex:0.9",
                                option { value: "point", selected: true, "Point / View" }
                                option { value: "boundary", "Boundary Search" }
                            }
                        }
                        div { id: "loc-point-fields", class: "loc-form-row",
                            label { class: "loc-mini-field", span { "Lat" } input { id: "loc-lat", class: "ctl-select", r#type: "number", step: "0.0001", placeholder: "3.149" } }
                            label { class: "loc-mini-field", span { "Lon" } input { id: "loc-lon", class: "ctl-select", r#type: "number", step: "0.0001", placeholder: "101.696" } }
                            label { class: "loc-mini-field", span { "Zoom" } input { id: "loc-zoom", class: "ctl-select", r#type: "number", step: "0.1", min: "4", max: "17", value: "11.5" } }
                            label { class: "loc-mini-field", span { "Pitch°" } input { id: "loc-pitch", class: "ctl-select", r#type: "number", step: "1", min: "0", max: "60", value: "0" } }
                            label { class: "loc-mini-field", span { "Bearing°" } input { id: "loc-bearing", class: "ctl-select", r#type: "number", step: "1", min: "-180", max: "180", value: "0" } }
                            button { id: "btn-loc-use-view", class: "btn btn-xs", r#type: "button", title: "Fill lat, lon, zoom, pitch, and bearing from current map view", "Use View" }
                        }
                        div { id: "loc-boundary-fields", class: "loc-form-row hidden",
                            input { id: "loc-query", class: "ctl-select", r#type: "text", placeholder: "Place or administrative boundary (e.g. Klang, Selangor)", style: "flex:1" }
                        }
                        div { style: "display:flex;justify-content:space-between;align-items:center;gap:8px",
                            span { style: "font-size:11px;color:var(--ink-3)", "Click any row to view/edit details. Star (★) sets your default view." }
                            div { style: "display:flex;gap:6px;flex-shrink:0",
                                button { id: "btn-loc-new", class: "btn btn-xs", r#type: "button", "+ New" }
                                button { id: "btn-loc-add", class: "btn btn-xs primary", r#type: "button", "+ Add Location" }
                            }
                        }
                    }
                    div { id: "loc-list", class: "saved-sims-list" }
                }
                div { id: "settings-pane-general", class: "modal-body hidden", style: "display:flex;flex-direction:column;gap:12px",
                    div { class: "loc-form", style: "gap:10px",
                        div { class: "loc-form-row",
                            label { class: "loc-mini-field", style: "flex:1.4",
                                span { "Default Timezone" }
                                select { id: "opt-timezone", class: "ctl-select",
                                    option { value: "local", selected: true, "Browser Local (Auto)" }
                                    option { value: "UTC", "UTC (GMT+0)" }
                                    option { value: "Asia/Kuala_Lumpur", "Malaysia — Asia/Kuala_Lumpur (MYT)" }
                                    option { value: "Asia/Singapore", "Singapore — Asia/Singapore (SGT)" }
                                    option { value: "Asia/Jakarta", "Indonesia West — Asia/Jakarta (WIB)" }
                                    option { value: "Asia/Bangkok", "Thailand — Asia/Bangkok (ICT)" }
                                    option { value: "Asia/Manila", "Philippines — Asia/Manila (PHT)" }
                                    option { value: "Asia/Tokyo", "Japan — Asia/Tokyo (JST)" }
                                    option { value: "Asia/Kolkata", "India — Asia/Kolkata (IST)" }
                                    option { value: "Australia/Sydney", "Australia — Australia/Sydney (AEST)" }
                                    option { value: "Europe/London", "UK — Europe/London (GMT/BST)" }
                                    option { value: "Europe/Berlin", "Central Europe — Europe/Berlin (CET)" }
                                    option { value: "America/New_York", "US Eastern — America/New_York (ET)" }
                                    option { value: "America/Chicago", "US Central — America/Chicago (CT)" }
                                    option { value: "America/Los_Angeles", "US Pacific — America/Los_Angeles (PT)" }
                                }
                            }
                            label { class: "loc-mini-field", style: "flex:0.8",
                                span { "Clock Format" }
                                select { id: "opt-settings-clock", class: "ctl-select",
                                    option { value: "12h", selected: true, "12-hour (AM/PM)" }
                                    option { value: "24h", "24-hour" }
                                }
                            }
                        }
                    }
                    div { style: "font-size:12.5px;color:var(--ink-2);line-height:1.5",
                        "Timezone, clock format, custom locations, default startup view, and display preferences are stored locally in your browser."
                    }
                    div { style: "display:flex;gap:8px;flex-wrap:wrap",
                        button { id: "btn-settings-reset-default", class: "btn", r#type: "button", "Reset Default Startup View" }
                        button { id: "btn-settings-clear-locs", class: "btn", r#type: "button", "Clear Custom Locations" }
                    }
                }
            }
        }
        // Recording Ready Preview & Download Modal
        div { id: "rec-preview-modal", class: "modal-backdrop hidden", role: "dialog", "aria-modal": "true",
            div { class: "hud modal-card", style: "max-width:680px;width:min(92vw,680px)",
                div { class: "inspector-head",
                    span { class: "inspector-title", "Recording Ready" }
                    button { id: "btn-rec-close", class: "btn btn-xs", "aria-label": "Close", "×" }
                }
                div { class: "modal-body", style: "display:flex;flex-direction:column;gap:10px",
                    video {
                        id: "rec-preview-video",
                        controls: true,
                        autoplay: true,
                        r#loop: true,
                        playsinline: true,
                        style: "width:100%;max-height:55vh;border-radius:8px;background:#000",
                    }
                    div { id: "rec-preview-meta", style: "font-size:12px;color:var(--ink-3)", "" }
                }
                div { class: "modal-foot",
                    span { style: "font-size:11px;color:var(--ink-3)", "Recorded locally in your browser." }
                    a { id: "btn-rec-download", class: "btn primary", style: "text-decoration:none", download: "arus-recording.mp4", "Download Video" }
                }
            }
        }
        // About, Curated-Data Disclaimer, Self-Hosting & Support Modal
        div { id: "about-modal", class: "modal-backdrop hidden", role: "dialog", "aria-modal": "true",
            div { class: "hud modal-card",
                div { class: "inspector-head",
                    span { class: "inspector-title", "About ARUS & Data Disclaimer" }
                    button { id: "btn-about-close", class: "btn btn-xs", "aria-label": "Close", "×" }
                }
                div { class: "modal-body", style: "display:flex;flex-direction:column;gap:12px;font-size:13px;line-height:1.5;color:var(--ink-2)",
                    div { style: "padding:10px 12px;border-radius:8px;background:var(--hud-well);border:1px solid var(--hud-border)",
                        strong { style: "color:var(--ink-1);display:block;margin-bottom:4px", "Curated Open-Data Screening Only" }
                        "This hosted instance serves regional weather, tide, and terrain datasets curated by the ARUS team. Open 30 m terrain and global NWP forecasts have resolution limits and never replace official flood warnings from your national meteorological or hydrology agency."
                    }
                    div {
                        strong { style: "color:var(--ink-1);display:block;margin-bottom:4px", "Own & Manage Your Own Data" }
                        "ARUS is open-source Rust software. Agencies, engineers, and researchers can build and self-host ARUS locally with private LiDAR DEMs, surveyed drainage networks, and live telemetry gauges."
                    }
                    div { style: "display:flex;flex-wrap:wrap;gap:8px;padding-top:4px",
                        a {
                            class: "btn",
                            href: "https://github.com/farhan-syah/arus",
                            target: "_blank",
                            rel: "noopener noreferrer",
                            "GitHub Repo ↗"
                        }
                        a {
                            class: "btn",
                            href: "https://github.com/farhan-syah/arus/issues/new",
                            target: "_blank",
                            rel: "noopener noreferrer",
                            "Report Issue / Suggest Feature ↗"
                        }
                        a {
                            class: "btn",
                            style: "text-decoration:none",
                            href: "https://ko-fi.com/farhansyah",
                            target: "_blank",
                            rel: "noopener noreferrer",
                            "Support on Ko-fi ↗"
                        }
                    }
                }
                div { class: "modal-foot",
                    span { style: "font-size:11px;color:var(--ink-3)", "Anonymous JS error telemetry helps strengthen ARUS (no PII or cookies)." }
                    button { id: "btn-about-ok", class: "btn primary", "Got it" }
                }
            }
        }
    }
}

/// Deployment-supplied SEO and Open Graph metadata for the ARUS Studio SSR page.
#[derive(Debug, Clone)]
pub struct StudioSeoMetadata {
    pub title: String,
    pub description: String,
    pub keywords: String,
    pub public_base_url: Option<String>,
}

impl Default for StudioSeoMetadata {
    fn default() -> Self {
        Self {
            title: "ARUS — Flood Simulation Studio".to_owned(),
            description: "Live 5-day flood outlook and interactive 2D shallow-water flood simulation studio. Explore rainfall scenarios, river basins, and flood interventions.".to_owned(),
            keywords: "flood map, live flood forecast, 2D shallow water simulation, hydrology, flood risk, ARUS".to_owned(),
            public_base_url: None,
        }
    }
}

fn escape_html_attr(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_json_str(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}

/// Renders the full-viewport ARUS Flood Simulation Studio HTML document via Dioxus SSR.
#[must_use]
pub fn render_studio_page_html(locale: Locale) -> String {
    render_studio_page_html_with_seo(locale, &StudioSeoMetadata::default())
}

/// Renders the ARUS Studio SSR page with full SEO, Open Graph, Twitter Card, PWA manifest,
/// JSON-LD `WebApplication` structured data, and `<noscript>` crawler content.
#[must_use]
pub fn render_studio_page_html_with_seo(_locale: Locale, seo: &StudioSeoMetadata) -> String {
    let body = dioxus_ssr::render_element(rsx! { StudioShell {} });
    let title = escape_html_attr(&seo.title);
    let desc = escape_html_attr(&seo.description);
    let keywords = escape_html_attr(&seo.keywords);
    let base = seo
        .public_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty());
    let canonical_tag = base
        .map(|b| format!("<link rel=\"canonical\" href=\"{}/\">", escape_html_attr(b)))
        .unwrap_or_default();
    let og_url_tag = base
        .map(|b| {
            format!(
                "<meta property=\"og:url\" content=\"{}/\"/>",
                escape_html_attr(b)
            )
        })
        .unwrap_or_default();
    let og_image_url = base
        .map(|b| format!("{}/assets/og-card.png", escape_html_attr(b)))
        .unwrap_or_else(|| "assets/og-card.png".to_owned());
    let json_ld_url = base
        .map(|b| format!(",\"url\":\"{}/\"", escape_json_str(b)))
        .unwrap_or_default();
    let json_ld = format!(
        "{{\"@context\":\"https://schema.org\",\"@type\":\"WebApplication\",\"name\":\"{}\",\"description\":\"{}\"{},\"applicationCategory\":\"UtilitiesApplication\",\"operatingSystem\":\"Any\",\"browserRequirements\":\"Requires WebGL and JavaScript\",\"isAccessibleForFree\":true,\"offers\":{{\"@type\":\"Offer\",\"price\":\"0\",\"priceCurrency\":\"USD\"}},\"codeRepository\":\"https://github.com/farhan-syah/arus\"}}",
        escape_json_str(&seo.title),
        escape_json_str(&seo.description),
        json_ld_url
    );
    let favicon = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E%3Crect width='32' height='32' rx='8' fill='%230284c7'/%3E%3Ctext x='16' y='22' text-anchor='middle' fill='white' font-family='sans-serif' font-size='18' font-weight='bold'%3EA%3C/text%3E%3C/svg%3E";
    format!(
        "<!doctype html><html lang=\"en\" data-theme=\"light\"><head>\
         <meta charset=\"utf-8\"/>\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"/>\
         <title>{title}</title>\
         <meta name=\"description\" content=\"{desc}\"/>\
         <meta name=\"keywords\" content=\"{keywords}\"/>\
         <meta name=\"robots\" content=\"index, follow, max-image-preview:large, max-snippet:-1\"/>\
         <meta name=\"theme-color\" content=\"#0284c7\"/>\
         {canonical_tag}\
         <meta property=\"og:type\" content=\"website\"/>\
         <meta property=\"og:site_name\" content=\"ARUS\"/>\
         <meta property=\"og:locale\" content=\"en_US\"/>\
         <meta property=\"og:title\" content=\"{title}\"/>\
         <meta property=\"og:description\" content=\"{desc}\"/>\
         {og_url_tag}\
         <meta property=\"og:image\" content=\"{og_image_url}\"/>\
         <meta property=\"og:image:width\" content=\"1200\"/>\
         <meta property=\"og:image:height\" content=\"630\"/>\
         <meta property=\"og:image:alt\" content=\"{title}\"/>\
         <meta name=\"twitter:card\" content=\"summary_large_image\"/>\
         <meta name=\"twitter:title\" content=\"{title}\"/>\
         <meta name=\"twitter:description\" content=\"{desc}\"/>\
         <meta name=\"twitter:image\" content=\"{og_image_url}\"/>\
         <link rel=\"icon\" type=\"image/svg+xml\" href=\"{favicon}\"/>\
         <link rel=\"apple-touch-icon\" href=\"assets/og-card.png\"/>\
         <link rel=\"manifest\" href=\"site.webmanifest\"/>\
         <link rel=\"stylesheet\" href=\"assets/maplibre-gl.css\"/>\
         <link rel=\"stylesheet\" href=\"assets/studio.css\"/>\
         <script type=\"application/ld+json\">{json_ld}</script>\
         <script src=\"assets/maplibre-gl.js\"></script>\
         </head><body>{body}\
         <noscript><main style=\"padding:24px;font-family:sans-serif;max-width:720px;margin:0 auto\">\
         <h1>{title}</h1><p>{desc}</p>\
         <p>Enable JavaScript to use the interactive 2D flood map, 5-day forecast scrubber, and simulation workbench.</p>\
         </main></noscript>\
         <script type=\"module\" src=\"assets/studio.js\"></script></body></html>"
    )
}
