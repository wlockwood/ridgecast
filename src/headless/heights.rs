//! Working out how high an antenna has to be.
//!
//! The inverse of evaluating a link: instead of asking whether a path closes at
//! the heights given, this asks what heights would make it close. That is usually
//! the more useful question when siting a mast, because the answer is what has to
//! be bought and built.
//!
//! The solver itself lives in [`crate::solve_height`], shared with the desktop
//! application. It is fast enough to answer inline, since it reuses one terrain
//! profile across every height it tries rather than re-sampling.

use super::engine::Engine;
use super::link::ReferenceLevel;
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::graph::models::ResolvedNodeProfile;
use crate::solve_height::{
    SolveHeightEndpoints, SolveHeightParams, SolveHeightTarget, solve_height_worker,
};

/// Which end of the link is allowed to move.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RaiseWhich {
    /// Raise the transmitting end only.
    Source,
    /// Raise the receiving end only.
    Target,
    /// Raise both to the same height, which is what a matched pair of masts
    /// means in practice.
    BothEqual,
    /// Raise both, each as little as it needs.
    BothIndependent,
}

impl RaiseWhich {
    pub const ALL: [Self; 4] = [
        Self::Source,
        Self::Target,
        Self::BothEqual,
        Self::BothIndependent,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Target => "target",
            Self::BothEqual => "both_equal",
            Self::BothIndependent => "both_independent",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|which| which.slug() == slug.trim().to_ascii_lowercase())
    }

    /// How the choice reads in a sentence.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Source => "raising the transmitting end only",
            Self::Target => "raising the receiving end only",
            Self::BothEqual => "raising both ends to the same height",
            Self::BothIndependent => "raising each end as little as it needs",
        }
    }

    fn endpoints(self) -> SolveHeightEndpoints {
        match self {
            Self::Source => SolveHeightEndpoints::Source,
            Self::Target => SolveHeightEndpoints::Target,
            Self::BothEqual => SolveHeightEndpoints::BothEqual,
            Self::BothIndependent => SolveHeightEndpoints::BothIndependent,
        }
    }
}

/// What the solve is aiming at.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeightGoal {
    /// 60% of the first Fresnel zone clear: the long-standing planning rule for
    /// a path that behaves like line of sight.
    Fresnel60,
    /// A specific fade margin in dB. Closing the link is not the same as making
    /// it reliable, so a margin is usually the honest target.
    FadeMargin(f64),
}

/// What a height solve asks for.
#[derive(Clone, Debug)]
pub struct HeightSolveRequest {
    pub raise: RaiseWhich,
    pub goal: HeightGoal,
    /// Ceiling on any height the solver may propose, in metres. A solve that
    /// cannot reach the goal below this reports failure rather than proposing a
    /// mast nobody will build.
    pub max_height_m: f64,
    /// What the margin is measured against.
    pub reference: ReferenceLevel,
}

impl HeightSolveRequest {
    pub fn new(goal: HeightGoal) -> Self {
        Self {
            raise: RaiseWhich::BothEqual,
            goal,
            max_height_m: 60.0,
            reference: ReferenceLevel::NoiseFloor,
        }
    }

    /// Rejects ceilings outside 1..1000 m and margin targets outside -20..60 dB (this also
    /// rejects NaN), so the solver never searches an implausible range.
    pub fn validate(&self) -> Result<(), String> {
        if !(1.0..=1000.0).contains(&self.max_height_m) {
            return Err(format!(
                "max_height_m must lie within 1..1000; got {}",
                self.max_height_m
            ));
        }
        if let HeightGoal::FadeMargin(margin) = self.goal
            && !(-20.0..=60.0).contains(&margin)
        {
            return Err(format!(
                "the target fade margin must lie within -20..60 dB; got {margin}"
            ));
        }
        Ok(())
    }
}

/// What a height solve produced.
#[derive(Clone, Debug, serde::Serialize)]
pub struct HeightSolveOutcome {
    pub surface_status: crate::engine::itm_dsm::SurfaceStatus,
    pub solved: bool,
    /// Height proposed for the transmitting end, in metres.
    pub source_height_m: f64,
    /// Height proposed for the receiving end, in metres.
    pub target_height_m: f64,
    /// Heights the two ends started at, so the change is visible.
    pub original_source_height_m: f64,
    pub original_target_height_m: f64,
    /// Fade margin the proposed heights achieve, in dB.
    pub resulting_margin_db: f64,
    /// Fresnel clearance the proposed heights achieve, as a percentage.
    pub resulting_clearance_percent: f64,
    /// The solver's own account of what it found.
    pub message: String,
    pub assumptions: Vec<String>,
    pub summary: String,
}

/// Solves for the antenna heights that meet `request` on the path between two
/// endpoints.
///
/// Not cancellable; use [`solve_cancellable`] from a job. `Ok` with `solved: false` means the
/// goal is unreachable under `max_height_m` (the best heights found are still reported);
/// `Err` means the request was invalid or no terrain was available for the path. Blocks while
/// terrain loads, so keep it off the UI thread.
pub fn solve(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    request: &HeightSolveRequest,
    ambient_noise: &AmbientNoiseConfig,
) -> Result<HeightSolveOutcome, String> {
    solve_cancellable(
        engine,
        from,
        to,
        frequency_mhz,
        request,
        ambient_noise,
        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
}

/// Worker-thread entry point with cancellation across preparation and evaluation.
#[allow(clippy::too_many_arguments)]
pub fn solve_cancellable(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    request: &HeightSolveRequest,
    ambient_noise: &AmbientNoiseConfig,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<HeightSolveOutcome, String> {
    request.validate()?;
    super::query::validate_coordinate(from.lat, from.lon)?;
    super::query::validate_coordinate(to.lat, to.lon)?;

    let land_cover_config = engine.land_cover_config();
    let _download_trigger = crate::engine::download_tracker::set_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
    );
    let evaluation = crate::link_eval::prepare_link_profile_with_settings(
        from,
        to,
        frequency_mhz,
        engine.terrain(),
        engine.land_cover(),
        &land_cover_config,
        &engine.propagation(),
        cancel,
    )
    .ok_or_else(|| {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return "height preparation canceled".to_string();
        }
        "no terrain was available for this path, so heights cannot be solved".to_string()
    })?;

    // The margin is measured at the receiving end, so that is the end whose
    // noise environment matters.
    let effective_noise_or_sens = match request.reference {
        ReferenceLevel::Sensitivity => to.rx_sensitivity_dbm,
        ReferenceLevel::NoiseFloor => {
            crate::engine::ambient_noise::calculate_for_node(
                to,
                frequency_mhz,
                engine.land_cover(),
                Some(engine.population()),
                ambient_noise,
                None,
                0,
            )
            .effective_noise_floor_dbm
        }
    };

    let params = SolveHeightParams {
        endpoints: request.raise.endpoints(),
        target: match request.goal {
            HeightGoal::Fresnel60 => SolveHeightTarget::Fresnel60,
            HeightGoal::FadeMargin(margin) => SolveHeightTarget::FadeMargin(margin),
        },
        max_height_m: request.max_height_m,
        effective_noise_or_sens,
    };
    let result = solve_height_worker(
        &evaluation,
        from,
        to,
        params,
        &land_cover_config,
        cancel.clone(),
    );

    let summary = if result.solved {
        format!(
            "{} at {:.1} m and {} at {:.1} m would give a {:.1} dB margin with {:.0}% Fresnel \
             clearance.",
            from.name,
            result.source_height_m,
            to.name,
            result.target_height_m,
            result.resulting_margin_db,
            result.resulting_clearance_pct
        )
    } else {
        format!(
            "No height up to {:.0} m reaches the target on this path. The best found was {:.1} m \
             and {:.1} m, giving {:.1} dB. {}",
            request.max_height_m,
            result.source_height_m,
            result.target_height_m,
            result.resulting_margin_db,
            result.message
        )
    };

    // Re-checked after the solve: a cancelled solver returns a partial result that must not
    // be reported as an answer.
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("height preparation canceled".into());
    }
    Ok(HeightSolveOutcome {
        surface_status: evaluation.surface_status.clone(),
        solved: result.solved,
        source_height_m: result.source_height_m,
        target_height_m: result.target_height_m,
        original_source_height_m: from.antenna_height_agl,
        original_target_height_m: to.antenna_height_agl,
        resulting_margin_db: result.resulting_margin_db,
        resulting_clearance_percent: result.resulting_clearance_pct,
        message: result.message,
        assumptions: vec![
            match request.goal {
                HeightGoal::Fresnel60 => {
                    "aiming for 60% of the first Fresnel zone clear, the usual threshold for a \
                     path that behaves like line of sight"
                        .to_string()
                }
                HeightGoal::FadeMargin(margin) => {
                    format!("aiming for a {margin:.1} dB fade margin")
                }
            },
            format!(
                "{}, up to {:.0} m",
                request.raise.describe(),
                request.max_height_m
            ),
            match request.reference {
                ReferenceLevel::NoiseFloor => format!(
                    "margin measured against a modelled noise floor of {effective_noise_or_sens:.1} \
                     dBm at the receiving end"
                ),
                ReferenceLevel::Sensitivity => format!(
                    "margin measured against the receiver's rated {effective_noise_or_sens:.1} dBm \
                     sensitivity, which ignores local noise"
                ),
            },
            "the heights are what the radio needs; whether a structure that tall can be built \
             there is a separate question"
                .to_string(),
        ],
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reasonable_request_validates() {
        HeightSolveRequest::new(HeightGoal::Fresnel60)
            .validate()
            .unwrap();
        HeightSolveRequest::new(HeightGoal::FadeMargin(12.0))
            .validate()
            .unwrap();
    }

    #[test]
    fn an_implausible_ceiling_is_refused() {
        let mut request = HeightSolveRequest::new(HeightGoal::Fresnel60);
        request.max_height_m = 0.0;
        assert!(request.validate().is_err());
        request.max_height_m = 5_000.0;
        assert!(request.validate().is_err());
    }

    #[test]
    fn an_absurd_margin_target_is_refused() {
        let mut request = HeightSolveRequest::new(HeightGoal::FadeMargin(200.0));
        assert!(request.validate().is_err());
        request.goal = HeightGoal::FadeMargin(-100.0);
        assert!(request.validate().is_err());
    }

    #[test]
    fn the_default_raises_both_ends_together() {
        // A matched pair is the common real-world case, and raising only one end
        // by default would quietly understate what a link costs.
        assert_eq!(
            HeightSolveRequest::new(HeightGoal::Fresnel60).raise,
            RaiseWhich::BothEqual
        );
    }

    #[test]
    fn each_choice_reads_as_a_sentence_rather_than_a_slug() {
        for which in RaiseWhich::ALL {
            let described = which.describe();
            assert!(described.starts_with("raising"), "{described}");
            assert!(!described.contains('_'), "{described}");
        }
    }

    #[test]
    fn every_choice_round_trips_through_its_slug() {
        for which in RaiseWhich::ALL {
            assert_eq!(RaiseWhich::from_slug(which.slug()), Some(which));
        }
        assert_eq!(RaiseWhich::from_slug("neither"), None);
    }
}
