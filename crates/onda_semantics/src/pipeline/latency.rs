//! Static processor latency declarations and `<instance>.latency` composition.
//! Reuses existing constant checking, exact integer evaluation, and proc-instance
//! helpers at each owner's effective sample clock.
use super::*;
use crate::generic_specialization::direct_proc_instance_from_expr;
use crate::proc_call_support::{has_cached_proc_field_marker, named_call_var_arg};
use crate::processor_lowering::{
    proc_runtime_analysis_options, top_level_sample_oversample_factor,
};
use crate::processor_views::ProcessorViewCatalog;

#[derive(Clone, Copy)]
struct RewriteClock {
    owner_factor: usize,
    defer_sr: bool,
    bare_top_level: bool,
    index_options: AnalysisOptions,
    size_options: AnalysisOptions,
}

impl RewriteClock {
    fn for_proc(own_factor: usize, defer_sr: bool, proc_options: AnalysisOptions) -> Self {
        Self {
            owner_factor: own_factor,
            defer_sr,
            bare_top_level: false,
            index_options: proc_options,
            size_options: proc_options,
        }
    }

    fn without_defer_sr(self) -> Self {
        Self {
            defer_sr: false,
            ..self
        }
    }

    fn at_size_clock(self) -> Self {
        Self {
            defer_sr: false,
            index_options: self.size_options,
            ..self
        }
    }
}

#[derive(Clone)]
struct InstanceBinding {
    proc_name: String,
    is_array: bool,
    array_len: Option<usize>,
    size_expr: Option<Expr>,
}

struct ResolvedInstance {
    proc_name: String,
    binding_name: String,
    effective_factor: usize,
    inherits_caller: bool,
    is_array: bool,
    array_len: Option<usize>,
    size_expr: Option<Expr>,
    array_owner_proc: Option<String>,
}

#[derive(Clone)]
struct DeferredIndexCheck {
    base: String,
    index_expr: Expr,
    array_len: Option<usize>,
}

struct ProcLatencyInfo {
    own_factor: usize,
    block_timed: bool,
    latency_expr: Option<Expr>,
    instances: HashMap<String, InstanceBinding>,
    declared_members: HashSet<String>,
}

/// Resolved processor latency metadata retained across lowering so materialized
/// oversampled processor calls validate `SR`-dependent declarations at their actual clock.
pub(super) struct ResolvedLatencies {
    procs: HashMap<String, ProcLatencyInfo>,
    memo: HashMap<(String, usize), u32>,
    deferred_reads: HashMap<String, std::collections::BTreeSet<String>>,
    deferred_index_checks: HashMap<String, Vec<DeferredIndexCheck>>,
    entry_samples: u32,
}

impl ResolvedLatencies {
    pub(super) fn entry_samples(&self) -> u32 {
        self.entry_samples
    }

    pub(super) fn resolve(
        program: &mut Program,
        artifacts: &SemanticConstArtifacts,
        options: AnalysisOptions,
        errors: &mut Vec<Diagnostic>,
    ) -> Self {
        let mut procs = HashMap::new();
        let mut top_latency = None;
        for block in &program.blocks {
            match block {
                Block::Latency(expr) => {
                    if top_latency.is_some() {
                        errors.push(Diagnostic::semantic_span(
                            "duplicate top-level latency declaration",
                            expr.loc(),
                        ));
                    } else {
                        top_latency = Some(expr.clone());
                    }
                }
                Block::Proc(proc) if proc.type_params.is_empty() => {
                    let declared_members = collect_declared_proc_members(proc);
                    if let Some(latency_expr) = &proc.latency {
                        if declared_members.contains("latency") {
                            errors.push(Diagnostic::semantic_span(
                                format!(
                                    "processor '{}' cannot declare both a latency expression and a member named 'latency'",
                                    proc.name
                                ),
                                latency_expr.loc(),
                            ));
                        }
                    }
                    let own_factor = proc_sample_oversample_factor(proc, options);
                    procs.insert(
                        proc.name.clone(),
                        ProcLatencyInfo {
                            own_factor,
                            block_timed: proc.outs_timing == OutputTiming::Block,
                            latency_expr: proc.latency.clone(),
                            instances: HashMap::new(),
                            declared_members,
                        },
                    );
                }
                _ => {}
            }
        }

        let proc_names = procs.keys().cloned().collect::<HashSet<_>>();

        // Seed init-bound processor instances for each concrete proc before rewriting `init`
        // so cross-proc references (including forward-declared procs) can resolve chains.
        for block in &program.blocks {
            let Block::Proc(proc) = block else {
                continue;
            };
            if !proc.type_params.is_empty() {
                continue;
            }
            let own_factor = procs.get(&proc.name).map_or(1, |info| info.own_factor);
            let proc_options = proc_runtime_analysis_options(options, own_factor);
            let instances =
                collect_proc_instances(&proc.init.body, &proc_names, artifacts, proc_options);
            if let Some(info) = procs.get_mut(&proc.name) {
                if instances.contains_key("latency") {
                    if let Some(latency_expr) = &info.latency_expr {
                        if !info.declared_members.contains("latency") {
                            errors.push(Diagnostic::semantic_span(
                                format!(
                                    "processor '{}' cannot declare both a latency expression and a member named 'latency'",
                                    proc.name
                                ),
                                latency_expr.loc(),
                            ));
                        }
                    }
                    info.declared_members.insert("latency".to_owned());
                }
                info.instances = instances;
            }
        }

        let top_entry_factor = top_level_sample_oversample_factor(program, options);
        let top_sample_options = proc_runtime_analysis_options(options, top_entry_factor);
        let top_host_clock = RewriteClock {
            owner_factor: top_entry_factor,
            defer_sr: false,
            bare_top_level: true,
            index_options: options,
            size_options: options,
        };
        let top_sample_clock = RewriteClock {
            index_options: top_sample_options,
            ..top_host_clock
        };
        let mut top_instances = HashMap::new();

        let mut resolver = LatencyResolver {
            procs,
            proc_names,
            memo: HashMap::new(),
            expanded_exprs: HashMap::new(),
            deferred_reads: HashMap::new(),
            deferred_index_checks: HashMap::new(),
            current_owner: None,
            visiting: HashSet::new(),
            visiting_arrays: HashSet::new(),
            artifacts,
            options,
        };

        // Rewrite `init` blocks first so proc arrays sized by an earlier `<instance>.latency`
        // acquire concrete lengths before `latency` declarations and runtime sections are checked.
        for block in &mut program.blocks {
            match block {
                Block::Proc(proc) if proc.type_params.is_empty() => {
                    let own_factor = resolver
                        .procs
                        .get(&proc.name)
                        .map_or(1, |info| info.own_factor);
                    let inherit_clock = own_factor == 1 && proc.name != "Main";
                    let proc_options = proc_runtime_analysis_options(options, own_factor);
                    let clock = RewriteClock::for_proc(own_factor, inherit_clock, proc_options);
                    resolver.current_owner = Some(proc.name.clone());
                    let init_instances = resolver.rewrite_init(&mut proc.init.body, clock, errors);
                    resolver.current_owner = None;
                    if let Some(info) = resolver.procs.get_mut(&proc.name) {
                        info.instances = init_instances;
                    }
                }
                Block::Init(init) => {
                    top_instances = resolver.rewrite_init(&mut init.body, top_host_clock, errors);
                }
                _ => {}
            }
        }

        let entry_samples = if let Some(mut expr) = top_latency {
            resolver.rewrite_expr_in_owner(&mut expr, &top_instances, top_sample_clock, errors);
            resolver
                .eval_latency_expr(&expr, top_sample_options, errors)
                .unwrap_or(0)
        } else if let Some(main_factor) = resolver.procs.get("Main").map(|info| info.own_factor) {
            resolver.resolve_proc("Main", main_factor, errors)
        } else {
            0
        };

        // Validate every concrete processor's own latency declaration at its declaration clock.
        let mut proc_list: Vec<(String, usize)> = resolver
            .procs
            .iter()
            .filter(|(_, info)| info.latency_expr.is_some())
            .map(|(name, info)| (name.clone(), info.own_factor))
            .collect();
        proc_list.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, factor) in proc_list {
            resolver.resolve_proc(&name, factor, errors);
        }

        // Rewrite `<instance>.latency` across all remaining sections, signatures, and graphs.
        for block in &mut program.blocks {
            match block {
                Block::Proc(proc) if proc.type_params.is_empty() => {
                    let (own_factor, init_instances) = resolver
                        .procs
                        .get(&proc.name)
                        .map(|info| (info.own_factor, info.instances.clone()))
                        .unwrap_or_else(|| (1, HashMap::new()));
                    let inherit_clock = own_factor == 1 && proc.name != "Main";
                    let proc_options = proc_runtime_analysis_options(options, own_factor);
                    let clock = RewriteClock::for_proc(own_factor, inherit_clock, proc_options);
                    resolver.current_owner = Some(proc.name.clone());
                    // All executable proc operations inherit the instance's oversampled clock
                    // via `CallContexts::callee`, while fixed array dimensions, static ranges,
                    // `when` indices, and `graph` edges stay at the declaration clock.
                    for body in [&mut proc.block_pre, &mut proc.block_post, &mut proc.sample] {
                        resolver.rewrite_stmts(body, &init_instances, clock, errors);
                    }
                    for event in &mut proc.events {
                        resolver.rewrite_event_params(
                            &mut event.params,
                            &init_instances,
                            clock,
                            errors,
                        );
                        let scoped = without_shadowed(
                            &init_instances,
                            event.params.iter().map(|p| p.name.as_str()),
                        );
                        resolver.rewrite_stmts(&mut event.body, &scoped, clock, errors);
                    }
                    for delegate in &mut proc.delegates {
                        resolver.rewrite_event_params(
                            &mut delegate.params,
                            &init_instances,
                            clock,
                            errors,
                        );
                    }
                    for task in &mut proc.tasks {
                        resolver.rewrite_stmts(&mut task.body, &init_instances, clock, errors);
                    }
                    for when in &mut proc.whens {
                        if let Some(index) = &mut when.target.index {
                            resolver.rewrite_expr_in_owner(
                                index,
                                &init_instances,
                                clock.without_defer_sr(),
                                errors,
                            );
                        }
                        let scoped = without_shadowed(
                            &init_instances,
                            when.bindings.iter().map(|b| b.name.as_str()),
                        );
                        resolver.rewrite_stmts(&mut when.body, &scoped, clock, errors);
                    }
                    for def in &mut proc.local_defs {
                        resolver.rewrite_fn_signature(def, &init_instances, clock, errors);
                        let scoped = without_shadowed(
                            &init_instances,
                            def.params.iter().map(|p| p.name.as_str()),
                        );
                        resolver.rewrite_stmts(&mut def.body, &scoped, clock, errors);
                    }
                    if let Some(graph) = &mut proc.graph {
                        resolver.rewrite_graph_in_owner(
                            graph,
                            &init_instances,
                            clock.without_defer_sr(),
                            errors,
                        );
                    }
                    resolver.current_owner = None;
                }
                Block::Block(exec) => {
                    resolver.rewrite_stmts(&mut exec.pre, &top_instances, top_host_clock, errors);
                    resolver.rewrite_stmts(&mut exec.post, &top_instances, top_host_clock, errors);
                    if let Some(sample) = &mut exec.sample {
                        resolver.rewrite_stmts(
                            &mut sample.body,
                            &top_instances,
                            top_sample_clock,
                            errors,
                        );
                    }
                }
                Block::Sample(sample) => {
                    resolver.rewrite_stmts(
                        &mut sample.body,
                        &top_instances,
                        top_sample_clock,
                        errors,
                    );
                }
                Block::Graph(graph) => {
                    resolver.rewrite_graph_in_owner(graph, &top_instances, top_host_clock, errors);
                }
                Block::Events(events) => {
                    for event in &mut events.events {
                        resolver.rewrite_event_params(
                            &mut event.params,
                            &top_instances,
                            top_host_clock,
                            errors,
                        );
                        let scoped = without_shadowed(
                            &top_instances,
                            event.params.iter().map(|p| p.name.as_str()),
                        );
                        resolver.rewrite_stmts(&mut event.body, &scoped, top_host_clock, errors);
                    }
                }
                Block::Delegates(delegates) => {
                    for delegate in &mut delegates.delegates {
                        resolver.rewrite_event_params(
                            &mut delegate.params,
                            &top_instances,
                            top_host_clock,
                            errors,
                        );
                    }
                }
                Block::Tasks(tasks) => {
                    for task in &mut tasks.tasks {
                        resolver.rewrite_stmts(
                            &mut task.body,
                            &top_instances,
                            top_host_clock,
                            errors,
                        );
                    }
                }
                Block::When(when) => {
                    if let Some(index) = &mut when.target.index {
                        resolver.rewrite_expr_in_owner(
                            index,
                            &top_instances,
                            top_host_clock,
                            errors,
                        );
                    }
                    let scoped = without_shadowed(
                        &top_instances,
                        when.bindings.iter().map(|b| b.name.as_str()),
                    );
                    resolver.rewrite_stmts(&mut when.body, &scoped, top_host_clock, errors);
                }
                _ => {}
            }
        }

        Self {
            procs: resolver.procs,
            memo: resolver.memo,
            deferred_reads: resolver.deferred_reads,
            deferred_index_checks: resolver.deferred_index_checks,
            entry_samples,
        }
    }

    /// Validate `SR`-dependent processor latency declarations at every effective
    /// oversampling factor reached by materialized runtime processor calls, including
    /// child latencies and indexed latency reads deferred into rate-inheriting callers.
    pub(super) fn validate_materialized(
        &mut self,
        defs: &[TypedFunction],
        views: &ProcessorViewCatalog,
        artifacts: &SemanticConstArtifacts,
        host: AnalysisOptions,
        errors: &mut Vec<Diagnostic>,
    ) {
        if self.procs.values().all(|info| info.latency_expr.is_none())
            && self.deferred_index_checks.is_empty()
        {
            return;
        }
        let proc_names = self.procs.keys().cloned().collect::<HashSet<_>>();
        let mut resolver = LatencyResolver {
            procs: std::mem::take(&mut self.procs),
            proc_names,
            memo: std::mem::take(&mut self.memo),
            expanded_exprs: HashMap::new(),
            deferred_reads: std::mem::take(&mut self.deferred_reads),
            deferred_index_checks: std::mem::take(&mut self.deferred_index_checks),
            current_owner: None,
            visiting: HashSet::new(),
            visiting_arrays: HashSet::new(),
            artifacts,
            options: host,
        };
        let mut checked_indices = HashSet::<(String, usize)>::new();
        for def in defs {
            let Some(operation) = views.operation(&def.name) else {
                continue;
            };
            let proc_name = operation.projection.proc_name();
            let Some(context) = def.compile_context else {
                continue;
            };
            let factor = (context.options().sample_rate / host.sample_rate)
                .round()
                .max(1.0) as usize;
            if resolver
                .procs
                .get(proc_name)
                .is_some_and(|info| info.latency_expr.is_some())
            {
                resolver.resolve_proc(proc_name, factor, errors);
            }
            if let Some(targets) = resolver.deferred_reads.get(proc_name).cloned() {
                for target in targets {
                    resolver.resolve_proc(&target, factor, errors);
                }
            }
            if factor > 1 && checked_indices.insert((proc_name.to_owned(), factor)) {
                if let Some(checks) = resolver.deferred_index_checks.get(proc_name).cloned() {
                    let eval_options = proc_runtime_analysis_options(host, factor);
                    for check in checks {
                        resolver.check_proc_array_latency_index(
                            &check.base,
                            &check.index_expr,
                            check.array_len,
                            eval_options,
                            errors,
                        );
                    }
                }
            }
        }
        self.procs = resolver.procs;
        self.memo = resolver.memo;
        self.deferred_reads = resolver.deferred_reads;
        self.deferred_index_checks = resolver.deferred_index_checks;
    }
}

struct LatencyResolver<'a> {
    procs: HashMap<String, ProcLatencyInfo>,
    proc_names: HashSet<String>,
    memo: HashMap<(String, usize), u32>,
    expanded_exprs: HashMap<String, Expr>,
    deferred_reads: HashMap<String, std::collections::BTreeSet<String>>,
    deferred_index_checks: HashMap<String, Vec<DeferredIndexCheck>>,
    current_owner: Option<String>,
    visiting: HashSet<String>,
    visiting_arrays: HashSet<(Option<String>, String)>,
    artifacts: &'a SemanticConstArtifacts,
    options: AnalysisOptions,
}

impl<'a> LatencyResolver<'a> {
    fn resolve_proc(
        &mut self,
        proc_name: &str,
        caller_factor: usize,
        errors: &mut Vec<Diagnostic>,
    ) -> u32 {
        let Some(info) = self.procs.get(proc_name) else {
            return 0;
        };
        let effective_factor = if info.own_factor > 1 {
            info.own_factor
        } else {
            caller_factor.max(1)
        };
        let key = (proc_name.to_owned(), effective_factor);
        if let Some(&samples) = self.memo.get(&key) {
            return samples;
        }
        let Some(mut expr) = info.latency_expr.clone() else {
            self.memo.insert(key, 0);
            return 0;
        };
        if !self.visiting.insert(proc_name.to_owned()) {
            errors.push(Diagnostic::semantic_span(
                format!("cyclic processor latency declaration involving '{proc_name}'"),
                expr.loc(),
            ));
            self.memo.insert(key, 0);
            return 0;
        }
        let own_factor = info.own_factor;
        let instances = self.procs[proc_name].instances.clone();
        let effective_options = proc_runtime_analysis_options(self.options, effective_factor);
        let size_options = proc_runtime_analysis_options(self.options, own_factor);
        let clock = RewriteClock {
            owner_factor: effective_factor,
            defer_sr: false,
            bare_top_level: false,
            index_options: effective_options,
            size_options,
        };
        let previous_owner = self.current_owner.replace(proc_name.to_owned());
        self.rewrite_expr_in_owner(&mut expr, &instances, clock, errors);
        self.current_owner = previous_owner;
        let samples = self
            .eval_latency_expr(&expr, effective_options, errors)
            .unwrap_or(0);
        self.visiting.remove(proc_name);
        self.memo.insert(key, samples);
        samples
    }

    /// Expand nested `<child>.latency` references inside a rate-inheriting processor's
    /// latency expression so `runtime_materialization` can fold `SR` per caller clock.
    /// Validation diagnostics belong to `resolve_proc`, so expansion stays silent.
    fn expanded_latency_expr(&mut self, proc_name: &str) -> Option<Expr> {
        if let Some(expr) = self.expanded_exprs.get(proc_name) {
            return Some(expr.clone());
        }
        let info = self.procs.get(proc_name)?;
        let mut expr = info.latency_expr.clone()?;
        if !self.visiting.insert(proc_name.to_owned()) {
            return None;
        }
        let instances = info.instances.clone();
        let own_factor = info.own_factor;
        let proc_options = proc_runtime_analysis_options(self.options, own_factor);
        let clock = RewriteClock::for_proc(own_factor, own_factor == 1, proc_options);
        let previous_owner = self.current_owner.take();
        let mut ignored = Vec::new();
        self.rewrite_expr_in_owner(&mut expr, &instances, clock, &mut ignored);
        self.current_owner = previous_owner;
        self.visiting.remove(proc_name);
        self.expanded_exprs
            .insert(proc_name.to_owned(), expr.clone());
        Some(expr)
    }

    fn eval_const_int_expr(
        &self,
        expr: &Expr,
        eval_options: AnalysisOptions,
        context: &str,
        type_error: &str,
        errors: &mut Vec<Diagnostic>,
    ) -> Option<i64> {
        let start = errors.len();
        let ty = ConstCheck::for_expression(expr, self.artifacts).expression(expr, errors);
        if errors.len() > start {
            for diag in &mut errors[start..] {
                diag.message.insert_str(0, &format!("{context}: "));
            }
            return None;
        }
        if let Some(ty) = ty {
            if !matches!(ty, PrimitiveType::I32 | PrimitiveType::I64) {
                errors.push(Diagnostic::semantic_span(type_error, expr.loc()));
                return None;
            }
        }
        eval_const_i64_expr_with_defs(
            expr,
            &HashMap::new(),
            &HashMap::new(),
            &self.artifacts.const_values,
            const_def_registry(self.artifacts),
            eval_options,
            context,
            &[],
            errors,
        )
    }

    fn eval_latency_expr(
        &self,
        expr: &Expr,
        eval_options: AnalysisOptions,
        errors: &mut Vec<Diagnostic>,
    ) -> Option<u32> {
        let value = self.eval_const_int_expr(
            expr,
            eval_options,
            "declared latency",
            "declared latency must be a compile-time integer in 0..=4294967295 samples",
            errors,
        )?;
        match u32::try_from(value) {
            Ok(samples) => Some(samples),
            Err(_) => {
                errors.push(Diagnostic::semantic_span(
                    format!(
                        "declared latency must be a compile-time integer in 0..=4294967295 samples; got {value}"
                    ),
                    expr.loc(),
                ));
                None
            }
        }
    }

    fn check_proc_array_latency_index(
        &self,
        base: &str,
        index_expr: &Expr,
        array_len: Option<usize>,
        eval_options: AnalysisOptions,
        errors: &mut Vec<Diagnostic>,
    ) -> Option<i64> {
        let type_error = format!(
            "processor array index in '{base}[...].latency' must be a compile-time integer; use '{base}.latency' for the array's shared latency"
        );
        let idx = self.eval_const_int_expr(
            index_expr,
            eval_options,
            "processor array latency index",
            &type_error,
            errors,
        )?;
        let out_of_bounds = match usize::try_from(idx) {
            Ok(idx) => array_len.is_some_and(|len| idx >= len),
            Err(_) => true,
        };
        if out_of_bounds {
            let range_label = array_len.map_or_else(|| "0..".to_owned(), |len| format!("0..{len}"));
            errors.push(Diagnostic::semantic_span(
                format!(
                    "processor array index {idx} in '{base}[...].latency' is out of bounds for {range_label}"
                ),
                index_expr.loc(),
            ));
            return None;
        }
        Some(idx)
    }

    /// Resolve a dot-separated instance path (`conv` or `outer.conv`) to the target
    /// processor metadata, effective oversampling factor, and array binding status.
    fn resolve_instance_chain(
        &self,
        path: &str,
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
    ) -> Option<ResolvedInstance> {
        let mut segments = path.split('.');
        let first = segments.next()?;
        let mut binding_name = first;
        let mut binding = owner_instances.get(first)?.clone();
        let mut factor = clock.owner_factor.max(1);
        let mut inherits_caller = factor == 1;
        let mut array_owner_proc = None;
        loop {
            let info = self.procs.get(&binding.proc_name)?;
            if info.own_factor > 1 {
                factor = info.own_factor;
                inherits_caller = false;
            } else if array_owner_proc.is_none() && clock.bare_top_level && info.block_timed {
                // Bare top-level `block:` executes at HOST_SR even under `sample N:`,
                // so block-timed (`kouts`) top-level child procs never inherit `N`.
                factor = 1;
                inherits_caller = false;
            }
            let Some(next_seg) = segments.next() else {
                if info.declared_members.contains("latency") {
                    return None;
                }
                return Some(ResolvedInstance {
                    proc_name: binding.proc_name,
                    binding_name: binding_name.to_owned(),
                    effective_factor: factor,
                    inherits_caller,
                    is_array: binding.is_array,
                    array_len: binding.array_len,
                    size_expr: binding.size_expr,
                    array_owner_proc,
                });
            };
            if binding.is_array {
                return None;
            }
            array_owner_proc = Some(binding.proc_name);
            binding_name = next_seg;
            binding = info.instances.get(next_seg)?.clone();
        }
    }

    fn resolve_array_len(
        &mut self,
        resolved: &ResolvedInstance,
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
    ) -> Option<usize> {
        if let Some(len) = resolved.array_len {
            return Some(len);
        }
        let mut size_expr = resolved.size_expr.clone()?;
        let visit_key = (
            resolved
                .array_owner_proc
                .clone()
                .or_else(|| self.current_owner.clone()),
            resolved.binding_name.clone(),
        );
        if !self.visiting_arrays.insert(visit_key.clone()) {
            return None;
        }
        let mut ignored = Vec::new();
        let previous_owner = self.current_owner.take();
        let eval_options = if let Some(owner_proc) = &resolved.array_owner_proc {
            let Some(info) = self.procs.get(owner_proc) else {
                self.current_owner = previous_owner;
                self.visiting_arrays.remove(&visit_key);
                return None;
            };
            let instances = info.instances.clone();
            let factor = info.own_factor;
            let opts = proc_runtime_analysis_options(self.options, factor);
            self.current_owner = Some(owner_proc.clone());
            self.rewrite_expr_in_owner(
                &mut size_expr,
                &instances,
                RewriteClock::for_proc(factor, false, opts),
                &mut ignored,
            );
            opts
        } else {
            self.current_owner = previous_owner.clone();
            self.rewrite_expr_in_owner(
                &mut size_expr,
                owner_instances,
                clock.at_size_clock(),
                &mut ignored,
            );
            clock.size_options
        };
        self.current_owner = previous_owner;
        self.visiting_arrays.remove(&visit_key);
        silent_const_array_len(&size_expr, self.artifacts, eval_options)
    }

    fn replacement_for_resolved(
        &mut self,
        resolved: &ResolvedInstance,
        loc: SourceLoc,
        defer_sr: bool,
        errors: &mut Vec<Diagnostic>,
    ) -> Expr {
        if defer_sr && resolved.inherits_caller {
            if let Some(mut expanded) = self.expanded_latency_expr(&resolved.proc_name) {
                if expr_depends_on_sample_rate(&expanded, self.artifacts) {
                    if let Some(owner) = &self.current_owner {
                        self.deferred_reads
                            .entry(owner.clone())
                            .or_default()
                            .insert(resolved.proc_name.clone());
                    }
                    set_expr_tree_loc(&mut expanded, &loc);
                    return expanded;
                }
            }
        }
        let samples = self.resolve_proc(&resolved.proc_name, resolved.effective_factor, errors);
        Expr::int(i64::from(samples)).with_loc(loc)
    }

    fn rewrite_expr_in_owner(
        &mut self,
        expr: &mut Expr,
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
        errors: &mut Vec<Diagnostic>,
    ) {
        if owner_instances.is_empty() {
            return;
        }
        expr.visit_mut(|node| {
            let loc = node.loc();
            match node {
                Expr::Var { name, .. } => {
                    if let Some(prefix) = name.strip_suffix(".latency") {
                        if let Some(resolved) =
                            self.resolve_instance_chain(prefix, owner_instances, clock)
                        {
                            *node = self.replacement_for_resolved(
                                &resolved,
                                loc,
                                clock.defer_sr,
                                errors,
                            );
                            return false;
                        }
                    }
                }
                Expr::UserCall { name, args, .. }
                    if name.strip_prefix(PROC_FIELD_SENTINEL_PREFIX)
                        == Some(PROC_INDEX_CALL_SENTINEL)
                        && has_cached_proc_field_marker(args) =>
                {
                    if named_call_var_arg(args, PROC_FIELD_SENTINEL_ARG) != Some("latency") {
                        return true;
                    }
                    let Some(base) =
                        named_call_var_arg(args, PROC_INDEX_BASE_ARG).map(str::to_owned)
                    else {
                        return true;
                    };
                    let Some(resolved) = self.resolve_instance_chain(&base, owner_instances, clock)
                    else {
                        return true;
                    };
                    if !resolved.is_array {
                        errors.push(Diagnostic::semantic_span(
                            format!(
                                "cannot index scalar processor instance '{base}' to read '.latency'"
                            ),
                            loc,
                        ));
                        return false;
                    }
                    let Some(index_arg) = args
                        .iter_mut()
                        .find(|arg| arg.name.as_deref() == Some(PROC_INDEX_EXPR_ARG))
                    else {
                        return false;
                    };
                    self.rewrite_expr_in_owner(&mut index_arg.expr, owner_instances, clock, errors);
                    let index_expr = index_arg.expr.clone();
                    let array_len = self.resolve_array_len(&resolved, owner_instances, clock);
                    if self
                        .check_proc_array_latency_index(
                            &base,
                            &index_expr,
                            array_len,
                            clock.index_options,
                            errors,
                        )
                        .is_none()
                    {
                        return false;
                    }
                    if clock.defer_sr && expr_depends_on_sample_rate(&index_expr, self.artifacts) {
                        if let Some(owner) = &self.current_owner {
                            self.deferred_index_checks
                                .entry(owner.clone())
                                .or_default()
                                .push(DeferredIndexCheck {
                                    base,
                                    index_expr,
                                    array_len,
                                });
                        }
                    }
                    *node = self.replacement_for_resolved(&resolved, loc, clock.defer_sr, errors);
                    return false;
                }
                Expr::ArrayCtor { spec, init, .. } => {
                    // Fixed array dimensions cannot depend on a caller's inherited sample rate.
                    self.rewrite_expr_in_owner(
                        &mut spec.size,
                        owner_instances,
                        clock.without_defer_sr(),
                        errors,
                    );
                    for value in init.iter_mut().flatten() {
                        self.rewrite_expr_in_owner(value, owner_instances, clock, errors);
                    }
                    return false;
                }
                _ if integer_binding_range_call(node).is_some() => {
                    // Static integer binding range bounds cannot depend on a caller's inherited
                    // sample rate, while the bound value itself follows `defer_sr`.
                    if let Expr::Call { args, .. } = node {
                        if let Some((value, bounds)) = args.split_first_mut() {
                            self.rewrite_expr_in_owner(value, owner_instances, clock, errors);
                            for bound in bounds {
                                self.rewrite_expr_in_owner(
                                    bound,
                                    owner_instances,
                                    clock.without_defer_sr(),
                                    errors,
                                );
                            }
                        }
                    }
                    return false;
                }
                _ => {}
            }
            true
        });
    }

    fn rewrite_event_params(
        &mut self,
        params: &mut [EventParamDecl],
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
        errors: &mut Vec<Diagnostic>,
    ) {
        if owner_instances.is_empty() {
            return;
        }
        let static_clock = clock.without_defer_sr();
        for param in params {
            if let EventParamType::Array { size, .. } | EventParamType::GenericArray { size, .. } =
                &mut param.ty
            {
                self.rewrite_expr_in_owner(size, owner_instances, static_clock, errors);
            }
            if let Some(default) = &mut param.default {
                self.rewrite_expr_in_owner(default, owner_instances, clock, errors);
            }
        }
    }

    fn rewrite_fn_signature(
        &mut self,
        def: &mut FunctionDef,
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
        errors: &mut Vec<Diagnostic>,
    ) {
        if owner_instances.is_empty() {
            return;
        }
        let static_clock = clock.without_defer_sr();
        for param in &mut def.params {
            match &mut param.ty {
                Some(FnParamType::SizedArray { size, .. }) => {
                    self.rewrite_expr_in_owner(size, owner_instances, static_clock, errors);
                }
                Some(FnParamType::Buffer(buffer) | FnParamType::BufferArray { buffer, .. }) => {
                    if let BufferChannels::Static(channels) = &mut buffer.channels {
                        self.rewrite_expr_in_owner(channels, owner_instances, static_clock, errors);
                    }
                }
                _ => {}
            }
            if let Some(default) = &mut param.default {
                self.rewrite_expr_in_owner(default, owner_instances, clock, errors);
            }
        }
        if let Some(FnReturnType::Array { size, .. }) = &mut def.return_ty {
            self.rewrite_expr_in_owner(size, owner_instances, static_clock, errors);
        }
    }

    fn rewrite_init(
        &mut self,
        body: &mut [Stmt],
        clock: RewriteClock,
        errors: &mut Vec<Diagnostic>,
    ) -> HashMap<String, InstanceBinding> {
        let mut init_instances = HashMap::new();
        for stmt in body {
            self.rewrite_stmt_in_owner(stmt, &init_instances, clock, errors);
            record_proc_instance_stmt(
                stmt,
                &self.proc_names,
                self.artifacts,
                clock.size_options,
                &mut init_instances,
            );
        }
        init_instances
    }

    fn rewrite_stmts(
        &mut self,
        body: &mut [Stmt],
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
        errors: &mut Vec<Diagnostic>,
    ) {
        if owner_instances.is_empty() {
            return;
        }
        for stmt in body {
            self.rewrite_stmt_in_owner(stmt, owner_instances, clock, errors);
        }
    }

    fn rewrite_stmt_in_owner(
        &mut self,
        stmt: &mut Stmt,
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
        errors: &mut Vec<Diagnostic>,
    ) {
        if owner_instances.is_empty() {
            return;
        }
        match stmt {
            Stmt::Assign {
                target,
                target_loc,
                decl_ty,
                expr,
                ..
            } => {
                match target {
                    AssignTarget::Var(name) => {
                        if let Some(prefix) = name.strip_suffix(".latency") {
                            if self
                                .resolve_instance_chain(prefix, owner_instances, clock)
                                .is_some()
                            {
                                errors.push(Diagnostic::semantic_span(
                                    format!(
                                        "cannot assign to read-only processor latency '{name}'"
                                    ),
                                    target_loc.clone(),
                                ));
                            }
                        }
                    }
                    AssignTarget::IndexedMember { base, field, .. }
                        if field == "latency"
                            && self
                                .resolve_instance_chain(base, owner_instances, clock)
                                .is_some_and(|resolved| resolved.is_array) =>
                    {
                        errors.push(Diagnostic::semantic_span(
                            format!(
                                "cannot assign to read-only processor latency '{base}[...].latency'"
                            ),
                            target_loc.clone(),
                        ));
                    }
                    _ => {}
                }
                target.visit_selectors_mut(|selector| {
                    self.rewrite_expr_in_owner(selector, owner_instances, clock, errors);
                });
                if let Some(DeclType::Array { size, .. } | DeclType::ArrayGeneric { size, .. }) =
                    decl_ty
                {
                    self.rewrite_expr_in_owner(
                        size,
                        owner_instances,
                        clock.without_defer_sr(),
                        errors,
                    );
                }
                self.rewrite_expr_in_owner(expr, owner_instances, clock, errors);
            }
            Stmt::Expr { expr, .. } | Stmt::Return { expr, .. } => {
                self.rewrite_expr_in_owner(expr, owner_instances, clock, errors);
            }
            Stmt::Print { values, .. } => {
                for value in values {
                    self.rewrite_expr_in_owner(value, owner_instances, clock, errors);
                }
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.rewrite_expr_in_owner(cond, owner_instances, clock, errors);
                self.rewrite_stmts(then_branch, owner_instances, clock, errors);
                self.rewrite_stmts(else_branch, owner_instances, clock, errors);
            }
            Stmt::For {
                var,
                start,
                end,
                step,
                body,
                ..
            } => {
                self.rewrite_expr_in_owner(start, owner_instances, clock, errors);
                self.rewrite_expr_in_owner(end, owner_instances, clock, errors);
                if let Some(step) = step {
                    self.rewrite_expr_in_owner(step, owner_instances, clock, errors);
                }
                let scoped = without_shadowed(owner_instances, [var.as_str()]);
                self.rewrite_stmts(body, &scoped, clock, errors);
            }
            Stmt::While { cond, body, .. } => {
                self.rewrite_expr_in_owner(cond, owner_instances, clock, errors);
                self.rewrite_stmts(body, owner_instances, clock, errors);
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
    }

    fn rewrite_graph_in_owner(
        &mut self,
        graph: &mut GraphBlock,
        owner_instances: &HashMap<String, InstanceBinding>,
        clock: RewriteClock,
        errors: &mut Vec<Diagnostic>,
    ) {
        if owner_instances.is_empty() {
            return;
        }
        let clock = clock.without_defer_sr();
        for edge in &mut graph.edges {
            self.rewrite_expr_in_owner(&mut edge.source, owner_instances, clock, errors);
            if let Some(delay) = &mut edge.delay {
                self.rewrite_expr_in_owner(delay, owner_instances, clock, errors);
            }
            for endpoint in &mut edge.dests {
                if let GraphEndpoint::ProcIndexedField { index, .. } = endpoint {
                    self.rewrite_expr_in_owner(index, owner_instances, clock, errors);
                }
            }
        }
    }
}

fn set_expr_tree_loc(expr: &mut Expr, loc: &SourceLoc) {
    expr.visit_mut(|node| {
        node.set_loc(loc.clone());
        true
    });
}

fn without_shadowed<'a>(
    instances: &HashMap<String, InstanceBinding>,
    names: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, InstanceBinding> {
    let mut scoped = instances.clone();
    for name in names {
        scoped.remove(name);
    }
    scoped
}

fn collect_declared_proc_members(proc: &ProcessorDef) -> HashSet<String> {
    proc.ins
        .iter()
        .chain(&proc.outs)
        .map(|decl| decl.name.clone())
        .chain(proc.params.iter().map(|decl| decl.name.clone()))
        .chain(proc.buffers.iter().map(|decl| decl.name.clone()))
        .chain(proc.events.iter().map(|event| event.name.clone()))
        .chain(proc.delegates.iter().map(|delegate| delegate.name.clone()))
        .collect()
}

fn silent_const_array_len(
    size: &Expr,
    artifacts: &SemanticConstArtifacts,
    options: AnalysisOptions,
) -> Option<usize> {
    let mut ignored = Vec::new();
    eval_const_array_size_with_defs(
        size,
        &HashMap::new(),
        &HashMap::new(),
        &artifacts.const_values,
        const_def_registry(artifacts),
        options,
        "processor array size",
        &[],
        &mut ignored,
    )
}

fn collect_proc_instances(
    init_body: &[Stmt],
    proc_names: &HashSet<String>,
    artifacts: &SemanticConstArtifacts,
    options: AnalysisOptions,
) -> HashMap<String, InstanceBinding> {
    let mut out = HashMap::new();
    for stmt in init_body {
        record_proc_instance_stmt(stmt, proc_names, artifacts, options, &mut out);
    }
    out
}

fn record_proc_instance_stmt(
    stmt: &Stmt,
    proc_names: &HashSet<String>,
    artifacts: &SemanticConstArtifacts,
    options: AnalysisOptions,
    instances: &mut HashMap<String, InstanceBinding>,
) {
    let Stmt::Assign {
        target: AssignTarget::Var(name),
        decl_ty,
        expr,
        ..
    } = stmt
    else {
        return;
    };
    let binding = if let Some(child) = direct_proc_instance_from_expr(expr, proc_names) {
        let (array_len, size_expr) = match expr {
            Expr::ArrayCtor { spec, .. } if child.is_array => {
                let len = silent_const_array_len(&spec.size, artifacts, options);
                (len, len.is_none().then(|| (*spec.size).clone()))
            }
            _ => (None, None),
        };
        Some(InstanceBinding {
            proc_name: child.proc_name,
            is_array: child.is_array,
            array_len,
            size_expr,
        })
    } else if let Some(DeclType::ArrayGeneric { elem, size }) = decl_ty {
        proc_names.contains(elem).then(|| {
            let len = silent_const_array_len(size, artifacts, options);
            InstanceBinding {
                proc_name: elem.clone(),
                is_array: true,
                array_len: len,
                size_expr: len.is_none().then(|| size.clone()),
            }
        })
    } else {
        None
    };
    if let Some(binding) = binding {
        instances.insert(name.clone(), binding);
    }
}
