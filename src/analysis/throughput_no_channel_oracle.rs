/// Frozen copy of the pre-optimization `estimate_route_throughput`, kept as an oracle.
///
/// It always builds the full pairwise conflict matrix, so it is O(hops^2) in `hops_conflict`
/// calls. The tests compare the optimized estimator against it bit for bit; do not "improve" it.
fn legacy_estimate_route_throughput(
    snapshot: &NetworkSnapshot,
    route_edges: &[EdgeIx],
    request: &ThroughputRequest,
    cancel: &CancellationToken,
) -> ThroughputResult {
    let mut warnings = vec![AnalysisWarning::ThroughputIsEstimate];

    let edges: Vec<&AnalysisEdge> = route_edges
        .iter()
        .filter_map(|&ix| snapshot.edges.get(ix as usize))
        .collect();

    if edges.is_empty() {
        return ThroughputResult {
            model: request.model,
            estimated_bps: None,
            bottleneck_bps: None,
            serial_bps: None,
            interference_aware_bps: None,
            limiting_edge: None,
            limiting_domain: Vec::new(),
            per_hop: Vec::new(),
            timed_out: false,
            warnings,
        };
    }

    let mut goodputs: Vec<Option<f64>> = Vec::with_capacity(edges.len());
    let mut per_hop = Vec::with_capacity(edges.len());
    let mut missing_rate = 0usize;

    for edge in &edges {
        let (airtime, goodput) = link_airtime_and_goodput(edge, &request.packet);
        if goodput.is_none() {
            missing_rate += 1;
        }
        goodputs.push(goodput);
        per_hop.push(HopAirtime {
            edge: edge.ix,
            from: edge.from,
            to: edge.to,
            goodput_bps: goodput,
            expected_airtime_seconds: airtime,
            expected_attempts: expected_attempts(edge),
        });
        if edge.channel_id.is_none() {
            push_unique(&mut warnings, AnalysisWarning::ChannelPlanMissing);
        }
        if edge.radio_id_from.is_none() || edge.radio_id_to.is_none() {
            push_unique(&mut warnings, AnalysisWarning::InterferenceModelMissing);
        }
    }
    if missing_rate > 0 {
        warnings.push(AnalysisWarning::PhyRateMissing {
            edges: missing_rate,
        });
    }

    // Model 1: the slowest hop, ignoring contention entirely.
    let mut bottleneck_bps: Option<f64> = None;
    let mut limiting_edge = None;
    if goodputs.iter().all(Option::is_some) {
        for (index, goodput) in goodputs.iter().enumerate() {
            let goodput = goodput.expect("checked above");
            if bottleneck_bps.is_none_or(|best| goodput < best) {
                bottleneck_bps = Some(goodput);
                limiting_edge = Some(edges[index].ix);
            }
        }
    }

    // Model 2: every hop shares one medium.
    let all_hops: Vec<usize> = (0..edges.len()).collect();
    let serial_bps = domain_capacity(&all_hops, &goodputs);

    // Model 3: only conflicting hops share a medium.
    let mut conflicts = vec![vec![false; edges.len()]; edges.len()];
    for a in 0..edges.len() {
        for b in (a + 1)..edges.len() {
            let clash = hops_conflict(edges[a], edges[b]);
            conflicts[a][b] = clash;
            conflicts[b][a] = clash;
        }
    }

    let mut timed_out = false;
    let mut domains = contention_domains(&conflicts);
    if request.exact_contention {
        if edges.len() > request.exact_hop_limit {
            timed_out = true;
            warnings.push(AnalysisWarning::ExactModeAborted {
                reason: format!(
                    "route has {} hops, above the exact-mode limit of {}",
                    edges.len(),
                    request.exact_hop_limit
                ),
            });
        } else {
            match maximal_cliques_bounded(
                &conflicts,
                Instant::now() + request.exact_timeout,
                cancel,
            ) {
                Some(cliques) if !cliques.is_empty() => domains = cliques,
                _ => {
                    timed_out = true;
                    let reason = if cancel.is_canceled() {
                        "maximal-clique enumeration was cancelled"
                    } else {
                        "maximal-clique enumeration exceeded its time budget"
                    };
                    warnings.push(AnalysisWarning::ExactModeAborted {
                        reason: reason.to_string(),
                    });
                }
            }
        }
    }

    let mut interference_aware_bps: Option<f64> = None;
    let mut limiting_domain = Vec::new();
    for domain in &domains {
        let Some(capacity) = domain_capacity(domain, &goodputs) else {
            interference_aware_bps = None;
            limiting_domain.clear();
            break;
        };
        if interference_aware_bps.is_none_or(|best| capacity < best) {
            interference_aware_bps = Some(capacity);
            limiting_domain = domain.iter().map(|&hop| edges[hop].ix).collect();
        }
    }

    let estimated_bps = match request.model {
        ThroughputModel::BottleneckUpperBound => bottleneck_bps,
        ThroughputModel::SerialSharedAirtime => serial_bps,
        ThroughputModel::InterferenceAware => interference_aware_bps,
    };

    ThroughputResult {
        model: request.model,
        estimated_bps,
        bottleneck_bps,
        serial_bps,
        interference_aware_bps,
        limiting_edge,
        limiting_domain,
        per_hop,
        timed_out,
        warnings,
    }
}
