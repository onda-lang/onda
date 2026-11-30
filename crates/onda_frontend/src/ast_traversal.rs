//! Shared whole-program and whole-block AST traversals covering both declaration
//! metadata expressions (type sizes, ranges, defaults, namespace arguments) and
//! executable statements. Exhaustive matches keep new AST variants from being
//! silently skipped by semantic passes.
use crate::ast::*;

impl Program {
    /// Visits every expression root in the program (declarations, type sizes,
    /// ranges, defaults, graphs, namespace arguments, and statements).
    pub fn visit_all_exprs(&self, mut visit: impl FnMut(&Expr)) {
        for block in &self.blocks {
            block.visit_all_exprs(&mut visit);
        }
    }

    /// Mutable counterpart of [`Self::visit_all_exprs`].
    pub fn visit_all_exprs_mut(&mut self, mut visit: impl FnMut(&mut Expr)) {
        for block in &mut self.blocks {
            block.visit_all_exprs_mut(&mut visit);
        }
    }
}

impl Block {
    /// Visits every expression root inside this block.
    pub fn visit_all_exprs(&self, mut visit: impl FnMut(&Expr)) {
        visit_block_exprs(self, &mut visit);
    }

    /// Mutable counterpart of [`Self::visit_all_exprs`].
    pub fn visit_all_exprs_mut(&mut self, mut visit: impl FnMut(&mut Expr)) {
        visit_block_exprs_mut(self, &mut visit);
    }

    /// Visits every executable statement inside this block in source order.
    pub fn visit_stmts(&self, mut visit: impl FnMut(&Stmt)) {
        visit_block_stmts(self, &mut visit);
    }
}

fn visit_decl_type(ty: Option<&DeclType>, visit: &mut impl FnMut(&Expr)) {
    match ty {
        Some(DeclType::Array { size, .. } | DeclType::ArrayGeneric { size, .. }) => visit(size),
        Some(
            DeclType::Scalar(_) | DeclType::Slice(_) | DeclType::Generic(_) | DeclType::Tuple(_),
        )
        | None => {}
    }
}

fn visit_decl_type_mut(ty: Option<&mut DeclType>, visit: &mut impl FnMut(&mut Expr)) {
    match ty {
        Some(DeclType::Array { size, .. } | DeclType::ArrayGeneric { size, .. }) => visit(size),
        Some(
            DeclType::Scalar(_) | DeclType::Slice(_) | DeclType::Generic(_) | DeclType::Tuple(_),
        )
        | None => {}
    }
}

fn visit_decl_range(range: Option<&DeclRange>, visit: &mut impl FnMut(&Expr)) {
    if let Some(range) = range {
        if let Some(min) = &range.min {
            visit(min);
        }
        visit(&range.max);
    }
}

fn visit_decl_range_mut(range: Option<&mut DeclRange>, visit: &mut impl FnMut(&mut Expr)) {
    if let Some(range) = range {
        if let Some(min) = &mut range.min {
            visit(min);
        }
        visit(&mut range.max);
    }
}

fn visit_port_decl(decl: &PortDecl, visit: &mut impl FnMut(&Expr)) {
    visit_decl_type(decl.ty.as_ref(), visit);
    if let Some(default) = &decl.default {
        visit(default);
    }
    visit_decl_range(decl.range.as_ref(), visit);
    if let Some(smoothing) = &decl.smoothing {
        visit(&smoothing.time_s);
    }
}

fn visit_port_decl_mut(decl: &mut PortDecl, visit: &mut impl FnMut(&mut Expr)) {
    visit_decl_type_mut(decl.ty.as_mut(), visit);
    if let Some(default) = &mut decl.default {
        visit(default);
    }
    visit_decl_range_mut(decl.range.as_mut(), visit);
    if let Some(smoothing) = &mut decl.smoothing {
        visit(&mut smoothing.time_s);
    }
}

fn visit_param_decl(decl: &ParamDecl, visit: &mut impl FnMut(&Expr)) {
    visit_decl_type(decl.ty.as_ref(), visit);
    if let Some(default) = &decl.default {
        visit(default);
    }
    visit_decl_range(decl.range.as_ref(), visit);
    for expr in [&decl.control.curve, &decl.control.step]
        .into_iter()
        .flatten()
    {
        visit(expr);
    }
}

fn visit_param_decl_mut(decl: &mut ParamDecl, visit: &mut impl FnMut(&mut Expr)) {
    visit_decl_type_mut(decl.ty.as_mut(), visit);
    if let Some(default) = &mut decl.default {
        visit(default);
    }
    visit_decl_range_mut(decl.range.as_mut(), visit);
    for expr in [&mut decl.control.curve, &mut decl.control.step]
        .into_iter()
        .flatten()
    {
        visit(expr);
    }
}

fn visit_buffer_type(ty: Option<&BufferType>, visit: &mut impl FnMut(&Expr)) {
    if let Some(BufferType {
        channels: BufferChannels::Static(expr),
        ..
    }) = ty
    {
        visit(expr);
    }
}

fn visit_buffer_type_mut(ty: Option<&mut BufferType>, visit: &mut impl FnMut(&mut Expr)) {
    if let Some(BufferType {
        channels: BufferChannels::Static(expr),
        ..
    }) = ty
    {
        visit(expr);
    }
}

fn visit_fn_param_type(ty: Option<&FnParamType>, visit: &mut impl FnMut(&Expr)) {
    match ty {
        Some(FnParamType::SizedArray { size, .. }) => visit(size),
        Some(FnParamType::Buffer(buffer) | FnParamType::BufferArray { buffer, .. }) => {
            if let BufferChannels::Static(expr) = &buffer.channels {
                visit(expr);
            }
        }
        Some(
            FnParamType::Primitive(_)
            | FnParamType::Struct(_)
            | FnParamType::Array(_)
            | FnParamType::ArrayGeneric(_)
            | FnParamType::BareBuffer
            | FnParamType::Tuple(_),
        )
        | None => {}
    }
}

fn visit_fn_param_type_mut(ty: Option<&mut FnParamType>, visit: &mut impl FnMut(&mut Expr)) {
    match ty {
        Some(FnParamType::SizedArray { size, .. }) => visit(size),
        Some(FnParamType::Buffer(buffer) | FnParamType::BufferArray { buffer, .. }) => {
            if let BufferChannels::Static(expr) = &mut buffer.channels {
                visit(expr);
            }
        }
        Some(
            FnParamType::Primitive(_)
            | FnParamType::Struct(_)
            | FnParamType::Array(_)
            | FnParamType::ArrayGeneric(_)
            | FnParamType::BareBuffer
            | FnParamType::Tuple(_),
        )
        | None => {}
    }
}

fn visit_event_param_type(ty: &EventParamType, visit: &mut impl FnMut(&Expr)) {
    match ty {
        EventParamType::Array { size, .. } | EventParamType::GenericArray { size, .. } => {
            visit(size)
        }
        EventParamType::Tuple(_)
        | EventParamType::Scalar(_)
        | EventParamType::GenericScalar { .. }
        | EventParamType::Slice { .. }
        | EventParamType::GenericSlice { .. } => {}
    }
}

fn visit_event_param_type_mut(ty: &mut EventParamType, visit: &mut impl FnMut(&mut Expr)) {
    match ty {
        EventParamType::Array { size, .. } | EventParamType::GenericArray { size, .. } => {
            visit(size)
        }
        EventParamType::Tuple(_)
        | EventParamType::Scalar(_)
        | EventParamType::GenericScalar { .. }
        | EventParamType::Slice { .. }
        | EventParamType::GenericSlice { .. } => {}
    }
}

fn visit_return_type(ty: Option<&FnReturnType>, visit: &mut impl FnMut(&Expr)) {
    match ty {
        Some(FnReturnType::Array { size, .. }) => visit(size),
        Some(FnReturnType::Scalar(_) | FnReturnType::Tuple(_)) | None => {}
    }
}

fn visit_return_type_mut(ty: Option<&mut FnReturnType>, visit: &mut impl FnMut(&mut Expr)) {
    match ty {
        Some(FnReturnType::Array { size, .. }) => visit(size),
        Some(FnReturnType::Scalar(_) | FnReturnType::Tuple(_)) | None => {}
    }
}

fn visit_const_decl(decl: &ConstDecl, visit: &mut impl FnMut(&Expr)) {
    if let Some(ConstType::Array { size, .. }) = &decl.ty {
        visit(size);
    }
    visit(&decl.expr);
}

fn visit_const_decl_mut(decl: &mut ConstDecl, visit: &mut impl FnMut(&mut Expr)) {
    if let Some(ConstType::Array { size, .. }) = &mut decl.ty {
        visit(size);
    }
    visit(&mut decl.expr);
}

fn visit_stmts_exprs(stmts: &[Stmt], visit: &mut impl FnMut(&Expr)) {
    for stmt in stmts {
        stmt.visit_statements(|statement| {
            if let Stmt::Assign { decl_ty, .. } = statement {
                visit_decl_type(decl_ty.as_ref(), visit);
            }
        });
        stmt.visit_exprs(|expr| visit(expr));
    }
}

fn visit_stmts_exprs_mut(stmts: &mut [Stmt], visit: &mut impl FnMut(&mut Expr)) {
    for stmt in stmts {
        stmt.visit_statements_mut(|statement| {
            if let Stmt::Assign { decl_ty, .. } = statement {
                visit_decl_type_mut(decl_ty.as_mut(), visit);
            }
        });
        stmt.visit_exprs_mut(|expr| visit(expr));
    }
}

fn visit_function(def: &FunctionDef, visit: &mut impl FnMut(&Expr)) {
    for param in &def.params {
        visit_fn_param_type(param.ty.as_ref(), visit);
        if let Some(default) = &param.default {
            visit(default);
        }
    }
    visit_return_type(def.return_ty.as_ref(), visit);
    visit_stmts_exprs(&def.body, visit);
}

fn visit_function_mut(def: &mut FunctionDef, visit: &mut impl FnMut(&mut Expr)) {
    for param in &mut def.params {
        visit_fn_param_type_mut(param.ty.as_mut(), visit);
        if let Some(default) = &mut param.default {
            visit(default);
        }
    }
    visit_return_type_mut(def.return_ty.as_mut(), visit);
    visit_stmts_exprs_mut(&mut def.body, visit);
}

fn visit_event(event: &EventDef, visit: &mut impl FnMut(&Expr)) {
    for param in &event.params {
        visit_event_param_type(&param.ty, visit);
        if let Some(default) = &param.default {
            visit(default);
        }
    }
    visit_stmts_exprs(&event.body, visit);
}

fn visit_event_mut(event: &mut EventDef, visit: &mut impl FnMut(&mut Expr)) {
    for param in &mut event.params {
        visit_event_param_type_mut(&mut param.ty, visit);
        if let Some(default) = &mut param.default {
            visit(default);
        }
    }
    visit_stmts_exprs_mut(&mut event.body, visit);
}

fn visit_delegate(delegate: &DelegateDef, visit: &mut impl FnMut(&Expr)) {
    for param in &delegate.params {
        visit_event_param_type(&param.ty, visit);
        if let Some(default) = &param.default {
            visit(default);
        }
    }
}

fn visit_delegate_mut(delegate: &mut DelegateDef, visit: &mut impl FnMut(&mut Expr)) {
    for param in &mut delegate.params {
        visit_event_param_type_mut(&mut param.ty, visit);
        if let Some(default) = &mut param.default {
            visit(default);
        }
    }
}

fn visit_when(when: &WhenDef, visit: &mut impl FnMut(&Expr)) {
    if let Some(index) = &when.target.index {
        visit(index);
    }
    visit_stmts_exprs(&when.body, visit);
}

fn visit_when_mut(when: &mut WhenDef, visit: &mut impl FnMut(&mut Expr)) {
    if let Some(index) = &mut when.target.index {
        visit(index);
    }
    visit_stmts_exprs_mut(&mut when.body, visit);
}

fn visit_graph(graph: &GraphBlock, visit: &mut impl FnMut(&Expr)) {
    for edge in &graph.edges {
        visit(&edge.source);
        if let Some(delay) = &edge.delay {
            visit(delay);
        }
        for dest in &edge.dests {
            if let GraphEndpoint::ProcIndexedField { index, .. } = dest {
                visit(index);
            }
        }
    }
}

fn visit_graph_mut(graph: &mut GraphBlock, visit: &mut impl FnMut(&mut Expr)) {
    for edge in &mut graph.edges {
        visit(&mut edge.source);
        if let Some(delay) = &mut edge.delay {
            visit(delay);
        }
        for dest in &mut edge.dests {
            if let GraphEndpoint::ProcIndexedField { index, .. } = dest {
                visit(index);
            }
        }
    }
}

fn visit_struct(struct_def: &StructDef, visit: &mut impl FnMut(&Expr)) {
    for field in &struct_def.fields {
        if let FieldType::Array(spec) = &field.ty {
            visit(&spec.size);
        }
        if let Some(default) = &field.default {
            visit(default);
        }
    }
    for method in &struct_def.methods {
        visit_function(method, visit);
    }
}

fn visit_struct_mut(struct_def: &mut StructDef, visit: &mut impl FnMut(&mut Expr)) {
    for field in &mut struct_def.fields {
        if let FieldType::Array(spec) = &mut field.ty {
            visit(&mut spec.size);
        }
        if let Some(default) = &mut field.default {
            visit(default);
        }
    }
    for method in &mut struct_def.methods {
        visit_function_mut(method, visit);
    }
}

fn visit_proc(proc: &ProcessorDef, visit: &mut impl FnMut(&Expr)) {
    for expr in [
        proc.latency.as_ref(),
        proc.ins_deferred_count.as_ref(),
        proc.outs_deferred_count.as_ref(),
        proc.params_deferred_count.as_ref(),
        proc.buffers_deferred_count.as_ref(),
        proc.sample_oversample_factor.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        visit(expr);
    }
    for ty in [
        proc.ins_deferred_default_ty.as_ref(),
        proc.outs_deferred_default_ty.as_ref(),
        proc.params_deferred_default_ty.as_ref(),
        proc.init.default_ty.as_ref(),
    ] {
        visit_decl_type(ty, visit);
    }
    visit_buffer_type(proc.buffers_deferred_default_ty.as_ref(), visit);
    for decl in proc.ins.iter().chain(&proc.outs) {
        visit_port_decl(decl, visit);
    }
    for decl in &proc.params {
        visit_param_decl(decl, visit);
    }
    for decl in &proc.buffers {
        visit_buffer_type(decl.ty.as_ref(), visit);
        if let Some(size) = &decl.array_size {
            visit(size);
        }
    }
    visit_stmts_exprs(&proc.init.body, visit);
    visit_stmts_exprs(&proc.block_pre, visit);
    visit_stmts_exprs(&proc.sample, visit);
    visit_stmts_exprs(&proc.block_post, visit);
    if let Some(graph) = &proc.graph {
        visit_graph(graph, visit);
    }
    for event in &proc.events {
        visit_event(event, visit);
    }
    for delegate in &proc.delegates {
        visit_delegate(delegate, visit);
    }
    for when in &proc.whens {
        visit_when(when, visit);
    }
    for task in &proc.tasks {
        visit_stmts_exprs(&task.body, visit);
    }
    for def in &proc.local_defs {
        visit_function(def, visit);
    }
}

fn visit_proc_mut(proc: &mut ProcessorDef, visit: &mut impl FnMut(&mut Expr)) {
    for expr in [
        proc.latency.as_mut(),
        proc.ins_deferred_count.as_mut(),
        proc.outs_deferred_count.as_mut(),
        proc.params_deferred_count.as_mut(),
        proc.buffers_deferred_count.as_mut(),
        proc.sample_oversample_factor.as_mut(),
    ]
    .into_iter()
    .flatten()
    {
        visit(expr);
    }
    for ty in [
        proc.ins_deferred_default_ty.as_mut(),
        proc.outs_deferred_default_ty.as_mut(),
        proc.params_deferred_default_ty.as_mut(),
        proc.init.default_ty.as_mut(),
    ] {
        visit_decl_type_mut(ty, visit);
    }
    visit_buffer_type_mut(proc.buffers_deferred_default_ty.as_mut(), visit);
    for decl in proc.ins.iter_mut().chain(&mut proc.outs) {
        visit_port_decl_mut(decl, visit);
    }
    for decl in &mut proc.params {
        visit_param_decl_mut(decl, visit);
    }
    for decl in &mut proc.buffers {
        visit_buffer_type_mut(decl.ty.as_mut(), visit);
        if let Some(size) = &mut decl.array_size {
            visit(size);
        }
    }
    visit_stmts_exprs_mut(&mut proc.init.body, visit);
    visit_stmts_exprs_mut(&mut proc.block_pre, visit);
    visit_stmts_exprs_mut(&mut proc.sample, visit);
    visit_stmts_exprs_mut(&mut proc.block_post, visit);
    if let Some(graph) = &mut proc.graph {
        visit_graph_mut(graph, visit);
    }
    for event in &mut proc.events {
        visit_event_mut(event, visit);
    }
    for delegate in &mut proc.delegates {
        visit_delegate_mut(delegate, visit);
    }
    for when in &mut proc.whens {
        visit_when_mut(when, visit);
    }
    for task in &mut proc.tasks {
        visit_stmts_exprs_mut(&mut task.body, visit);
    }
    for def in &mut proc.local_defs {
        visit_function_mut(def, visit);
    }
}

fn visit_namespace_segments(segments: &[NamespaceRefSegment], visit: &mut impl FnMut(&Expr)) {
    for segment in segments {
        if let Some(args) = &segment.args {
            for arg in args {
                visit(&arg.expr);
            }
        }
    }
}

fn visit_namespace_segments_mut(
    segments: &mut [NamespaceRefSegment],
    visit: &mut impl FnMut(&mut Expr),
) {
    for segment in segments {
        if let Some(args) = &mut segment.args {
            for arg in args {
                visit(&mut arg.expr);
            }
        }
    }
}

fn visit_namespace(namespace: &NamespaceDecl, visit: &mut impl FnMut(&Expr)) {
    for param in &namespace.params {
        visit(&param.default);
    }
    for item in &namespace.items {
        match item {
            NamespaceItem::Enum(_) => {}
            NamespaceItem::Assert(assert_decl) => visit(&assert_decl.expr),
            NamespaceItem::Const(decl) => visit_const_decl(decl, visit),
            NamespaceItem::Struct(struct_def) => visit_struct(struct_def, visit),
            NamespaceItem::Def(def) => visit_function(def, visit),
            NamespaceItem::Proc(proc) => visit_proc(proc, visit),
            NamespaceItem::Namespace(inner) => visit_namespace(inner, visit),
            NamespaceItem::Alias(alias) => visit_namespace_segments(&alias.target, visit),
            NamespaceItem::Use(use_decl) => visit_namespace_segments(&use_decl.target, visit),
        }
    }
}

fn visit_namespace_mut(namespace: &mut NamespaceDecl, visit: &mut impl FnMut(&mut Expr)) {
    for param in &mut namespace.params {
        visit(&mut param.default);
    }
    for item in &mut namespace.items {
        match item {
            NamespaceItem::Enum(_) => {}
            NamespaceItem::Assert(assert_decl) => visit(&mut assert_decl.expr),
            NamespaceItem::Const(decl) => visit_const_decl_mut(decl, visit),
            NamespaceItem::Struct(struct_def) => visit_struct_mut(struct_def, visit),
            NamespaceItem::Def(def) => visit_function_mut(def, visit),
            NamespaceItem::Proc(proc) => visit_proc_mut(proc, visit),
            NamespaceItem::Namespace(inner) => visit_namespace_mut(inner, visit),
            NamespaceItem::Alias(alias) => visit_namespace_segments_mut(&mut alias.target, visit),
            NamespaceItem::Use(use_decl) => {
                visit_namespace_segments_mut(&mut use_decl.target, visit)
            }
        }
    }
}

fn visit_block_exprs(block: &Block, visit: &mut impl FnMut(&Expr)) {
    match block {
        Block::Enum(_) => {}
        Block::Latency(expr) | Block::Assert(AssertDecl { expr, .. }) => visit(expr),
        Block::Ins(ports) | Block::Outs(ports) | Block::KOuts(ports) => {
            if let Some(count) = &ports.deferred_count {
                visit(count);
            }
            visit_decl_type(ports.deferred_default_ty.as_ref(), visit);
            for decl in &ports.decls {
                visit_port_decl(decl, visit);
            }
        }
        Block::Params(params) => {
            if let Some(count) = &params.deferred_count {
                visit(count);
            }
            visit_decl_type(params.deferred_default_ty.as_ref(), visit);
            for decl in &params.decls {
                visit_param_decl(decl, visit);
            }
        }
        Block::Buffers(buffers) => {
            if let Some(count) = &buffers.deferred_count {
                visit(count);
            }
            visit_buffer_type(buffers.deferred_default_ty.as_ref(), visit);
            for decl in &buffers.decls {
                visit_buffer_type(decl.ty.as_ref(), visit);
                if let Some(size) = &decl.array_size {
                    visit(size);
                }
            }
        }
        Block::Const(decl) => visit_const_decl(decl, visit),
        Block::Events(events) => {
            for event in &events.events {
                visit_event(event, visit);
            }
        }
        Block::Delegates(delegates) => {
            for delegate in &delegates.delegates {
                visit_delegate(delegate, visit);
            }
        }
        Block::When(when) => visit_when(when, visit),
        Block::Tasks(tasks) => {
            for task in &tasks.tasks {
                visit_stmts_exprs(&task.body, visit);
            }
        }
        Block::Namespace(namespace) => visit_namespace(namespace, visit),
        Block::NamespaceAlias(alias) => visit_namespace_segments(&alias.target, visit),
        Block::Use(use_decl) => visit_namespace_segments(&use_decl.target, visit),
        Block::Proc(proc) => visit_proc(proc, visit),
        Block::Struct(struct_def) => visit_struct(struct_def, visit),
        Block::Def(def) => visit_function(def, visit),
        Block::Init(init) => {
            visit_decl_type(init.default_ty.as_ref(), visit);
            visit_stmts_exprs(&init.body, visit);
        }
        Block::Block(exec) => {
            visit_stmts_exprs(&exec.pre, visit);
            if let Some(sample) = &exec.sample {
                if let Some(factor) = &sample.oversample_factor {
                    visit(factor);
                }
                visit_stmts_exprs(&sample.body, visit);
            }
            visit_stmts_exprs(&exec.post, visit);
        }
        Block::Sample(sample) => {
            if let Some(factor) = &sample.oversample_factor {
                visit(factor);
            }
            visit_stmts_exprs(&sample.body, visit);
        }
        Block::Graph(graph) => visit_graph(graph, visit),
    }
}

fn visit_block_exprs_mut(block: &mut Block, visit: &mut impl FnMut(&mut Expr)) {
    match block {
        Block::Enum(_) => {}
        Block::Latency(expr) | Block::Assert(AssertDecl { expr, .. }) => visit(expr),
        Block::Ins(ports) | Block::Outs(ports) | Block::KOuts(ports) => {
            if let Some(count) = &mut ports.deferred_count {
                visit(count);
            }
            visit_decl_type_mut(ports.deferred_default_ty.as_mut(), visit);
            for decl in &mut ports.decls {
                visit_port_decl_mut(decl, visit);
            }
        }
        Block::Params(params) => {
            if let Some(count) = &mut params.deferred_count {
                visit(count);
            }
            visit_decl_type_mut(params.deferred_default_ty.as_mut(), visit);
            for decl in &mut params.decls {
                visit_param_decl_mut(decl, visit);
            }
        }
        Block::Buffers(buffers) => {
            if let Some(count) = &mut buffers.deferred_count {
                visit(count);
            }
            visit_buffer_type_mut(buffers.deferred_default_ty.as_mut(), visit);
            for decl in &mut buffers.decls {
                visit_buffer_type_mut(decl.ty.as_mut(), visit);
                if let Some(size) = &mut decl.array_size {
                    visit(size);
                }
            }
        }
        Block::Const(decl) => visit_const_decl_mut(decl, visit),
        Block::Events(events) => {
            for event in &mut events.events {
                visit_event_mut(event, visit);
            }
        }
        Block::Delegates(delegates) => {
            for delegate in &mut delegates.delegates {
                visit_delegate_mut(delegate, visit);
            }
        }
        Block::When(when) => visit_when_mut(when, visit),
        Block::Tasks(tasks) => {
            for task in &mut tasks.tasks {
                visit_stmts_exprs_mut(&mut task.body, visit);
            }
        }
        Block::Namespace(namespace) => visit_namespace_mut(namespace, visit),
        Block::NamespaceAlias(alias) => visit_namespace_segments_mut(&mut alias.target, visit),
        Block::Use(use_decl) => visit_namespace_segments_mut(&mut use_decl.target, visit),
        Block::Proc(proc) => visit_proc_mut(proc, visit),
        Block::Struct(struct_def) => visit_struct_mut(struct_def, visit),
        Block::Def(def) => visit_function_mut(def, visit),
        Block::Init(init) => {
            visit_decl_type_mut(init.default_ty.as_mut(), visit);
            visit_stmts_exprs_mut(&mut init.body, visit);
        }
        Block::Block(exec) => {
            visit_stmts_exprs_mut(&mut exec.pre, visit);
            if let Some(sample) = &mut exec.sample {
                if let Some(factor) = &mut sample.oversample_factor {
                    visit(factor);
                }
                visit_stmts_exprs_mut(&mut sample.body, visit);
            }
            visit_stmts_exprs_mut(&mut exec.post, visit);
        }
        Block::Sample(sample) => {
            if let Some(factor) = &mut sample.oversample_factor {
                visit(factor);
            }
            visit_stmts_exprs_mut(&mut sample.body, visit);
        }
        Block::Graph(graph) => visit_graph_mut(graph, visit),
    }
}

fn visit_stmt_slice(stmts: &[Stmt], visit: &mut impl FnMut(&Stmt)) {
    for stmt in stmts {
        stmt.visit_statements(|s| visit(s));
    }
}

fn visit_proc_stmts(proc: &ProcessorDef, visit: &mut impl FnMut(&Stmt)) {
    visit_stmt_slice(&proc.init.body, visit);
    visit_stmt_slice(&proc.block_pre, visit);
    visit_stmt_slice(&proc.sample, visit);
    visit_stmt_slice(&proc.block_post, visit);
    for event in &proc.events {
        visit_stmt_slice(&event.body, visit);
    }
    for when in &proc.whens {
        visit_stmt_slice(&when.body, visit);
    }
    for task in &proc.tasks {
        visit_stmt_slice(&task.body, visit);
    }
    for def in &proc.local_defs {
        visit_stmt_slice(&def.body, visit);
    }
}

fn visit_namespace_stmts(namespace: &NamespaceDecl, visit: &mut impl FnMut(&Stmt)) {
    for item in &namespace.items {
        match item {
            NamespaceItem::Def(def) => visit_stmt_slice(&def.body, visit),
            NamespaceItem::Struct(struct_def) => {
                for method in &struct_def.methods {
                    visit_stmt_slice(&method.body, visit);
                }
            }
            NamespaceItem::Proc(proc) => visit_proc_stmts(proc, visit),
            NamespaceItem::Namespace(inner) => visit_namespace_stmts(inner, visit),
            NamespaceItem::Enum(_)
            | NamespaceItem::Assert(_)
            | NamespaceItem::Const(_)
            | NamespaceItem::Alias(_)
            | NamespaceItem::Use(_) => {}
        }
    }
}

fn visit_block_stmts(block: &Block, visit: &mut impl FnMut(&Stmt)) {
    match block {
        Block::Init(init) => visit_stmt_slice(&init.body, visit),
        Block::Block(exec) => {
            visit_stmt_slice(&exec.pre, visit);
            if let Some(sample) = &exec.sample {
                visit_stmt_slice(&sample.body, visit);
            }
            visit_stmt_slice(&exec.post, visit);
        }
        Block::Sample(sample) => visit_stmt_slice(&sample.body, visit),
        Block::Events(events) => {
            for event in &events.events {
                visit_stmt_slice(&event.body, visit);
            }
        }
        Block::When(when) => visit_stmt_slice(&when.body, visit),
        Block::Tasks(tasks) => {
            for task in &tasks.tasks {
                visit_stmt_slice(&task.body, visit);
            }
        }
        Block::Def(def) => visit_stmt_slice(&def.body, visit),
        Block::Struct(struct_def) => {
            for method in &struct_def.methods {
                visit_stmt_slice(&method.body, visit);
            }
        }
        Block::Proc(proc) => visit_proc_stmts(proc, visit),
        Block::Namespace(namespace) => visit_namespace_stmts(namespace, visit),
        Block::Enum(_)
        | Block::Latency(_)
        | Block::Assert(_)
        | Block::Ins(_)
        | Block::Outs(_)
        | Block::KOuts(_)
        | Block::Params(_)
        | Block::Buffers(_)
        | Block::Const(_)
        | Block::Delegates(_)
        | Block::NamespaceAlias(_)
        | Block::Use(_)
        | Block::Graph(_) => {}
    }
}
