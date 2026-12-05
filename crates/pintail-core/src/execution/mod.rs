// Ported from duckdb/src/execution/physical_plan_generator.cpp, duckdb/src/execution/
// physical_plan/plan_*.cpp and duckdb/src/parallel/{pipeline,meta_pipeline,
// pipeline_executor,executor}.cpp @ rust-port-baseline
//
//! Execution: turning a logical plan into physical operators, splitting those into pipelines
//! (a source, streaming operators, a sink) and running the pipelines in dependency order on
//! the calling thread.

pub mod art;
pub mod asof_loop_join;
pub mod copy_batch;
pub mod csv;
pub mod csv_sniffer;
pub mod csv_state_machine;
mod cte_fanout;
pub mod expression_executor;
pub mod external_sort;
pub mod file_system;
pub mod group_table;
pub mod interrupt;
pub mod join;
pub mod join_filter;
pub mod json_inference;
pub mod json_scan;
pub mod match_recognize;
pub mod metric_catalog;
pub mod multi_file;
pub mod parquet;
mod parquet_pages;
pub mod parquet_schema;
mod parquet_typed;
pub mod parquet_variant;
pub mod parquet_writer;
pub mod physical;
pub mod pivot;
pub mod profiler;
pub mod result_stream;
pub mod scan_read_ahead;
pub mod temporary;
pub mod tpc_generate;
pub mod user_copy;
pub(crate) mod workers;
pub mod zone_map;

use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};
use parking_lot::Mutex;
use physical::*;
use pintail_common::Result;
use pintail_common::column_data::ColumnDataCollection;
use pintail_common::vector::DataChunk;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub mod alter;
pub mod constraints;
mod merge;
pub mod random_engine;
mod special_joins;
mod streaming_window;
mod upsert;
mod window;
pub use window::set_streaming as set_streaming_windows;

/// A projection does not compute what is dropped right after it.
fn create_column_select(mut op: LogicalOperator) -> Box<dyn PhysicalOperator> {
    let types = op.types();
    let LogicalOperatorKind::ColumnSelect { keep } = &op.kind else {
        unreachable!("the caller checked")
    };
    let mut child = op.children.remove(0);
    let bindings = child.column_bindings();
    let positions: Vec<usize> = keep
        .iter()
        .map(|binding| {
            bindings
                .iter()
                .position(|b| b == binding)
                .expect("a column of the child")
        })
        .collect();
    if let LogicalOperatorKind::Projection { expressions, .. } = &mut child.kind {
        *expressions = positions.iter().map(|&p| expressions[p].clone()).collect();
        return create_physical(child);
    }
    Box::new(PhysicalColumnSelect {
        types,
        positions,
        children: vec![create_physical(child)],
    })
}

/// `targets` as columns of the operator returned: `child`, under a projection that adds the
/// targets that are not its columns (the collated keys of an ORDER BY or DISTINCT), with the
/// number of columns `child` had when one was added.
fn computed_targets(
    child: Box<dyn PhysicalOperator>,
    targets: Vec<crate::planner::expression::BoundExpr>,
) -> (
    Box<dyn PhysicalOperator>,
    Vec<crate::planner::expression::BoundExpr>,
    Option<usize>,
) {
    use crate::planner::expression::{BoundExpr, BoundExprKind};
    if targets.iter().all(|t| matches!(t.kind, BoundExprKind::Reference(_))) {
        return (child, targets, None);
    }
    let input = child.types().to_vec();
    let mut expressions: Vec<BoundExpr> = input
        .iter()
        .enumerate()
        .map(|(i, ty)| BoundExpr::new(BoundExprKind::Reference(i), ty.clone()))
        .collect();
    let mut keys = Vec::with_capacity(targets.len());
    for target in targets {
        if matches!(target.kind, BoundExprKind::Reference(_)) {
            keys.push(target);
        } else {
            let ty = target.return_type.clone();
            keys.push(BoundExpr::new(BoundExprKind::Reference(expressions.len()), ty));
            expressions.push(target);
        }
    }
    let types = expressions.iter().map(|e| e.return_type.clone()).collect();
    let projection = Box::new(PhysicalProjection {
        types,
        expressions,
        children: vec![child],
    });
    (projection, keys, Some(input.len()))
}

/// `op` without the columns [`computed_targets`] added.
fn drop_computed(op: Box<dyn PhysicalOperator>, columns: Option<usize>) -> Box<dyn PhysicalOperator> {
    let Some(columns) = columns else {
        return op;
    };
    Box::new(PhysicalColumnSelect {
        types: op.types()[..columns].to_vec(),
        positions: (0..columns).collect(),
        children: vec![op],
    })
}

/// An ORDER BY (or TopN) whose keys may be expressions of its input.
fn order_plan(
    orders: Vec<crate::planner::logical::BoundOrderByNode>,
    top: Option<(u64, u64)>,
    child: Box<dyn PhysicalOperator>,
    dynamic: Option<Arc<join_filter::TopNFilter>>,
) -> Box<dyn PhysicalOperator> {
    let modifiers: Vec<_> = orders.iter().map(|o| o.modifiers).collect();
    let (child, keys, columns) = computed_targets(child, orders.into_iter().map(|o| o.expr).collect());
    let orders = keys
        .into_iter()
        .zip(modifiers)
        .map(|(expr, modifiers)| crate::planner::logical::BoundOrderByNode { modifiers, expr })
        .collect();
    let mut order = PhysicalOrder::new(orders, top, child);
    order.dynamic = dynamic;
    drop_computed(Box::new(order), columns)
}

/// `PhysicalPlanGenerator::CreatePlan`.
pub fn create_plan(mut op: LogicalOperator) -> Box<dyn PhysicalOperator> {
    join_filter::push_join_filters(&mut op);
    create_physical(op)
}

/// Points the scans of the CTE whose table was `old` at `fresh`, in the plans of subqueries and
/// recursive CTEs too.
fn renew_cte_scans(
    op: &mut LogicalOperator,
    old: *const Mutex<ColumnDataCollection>,
    fresh: &Arc<Mutex<ColumnDataCollection>>,
) {
    match &mut op.kind {
        LogicalOperatorKind::CteRef { data, .. } if Arc::as_ptr(data) == old => *data = fresh.clone(),
        LogicalOperatorKind::RecursiveCte {
            recursive, unresolved, ..
        } => {
            renew_cte_scans(recursive, old, fresh);
            renew_cte_scans(unresolved, old, fresh);
        }
        LogicalOperatorKind::LateralJoin { right, .. } => renew_cte_scans(right, old, fresh),
        _ => {}
    }
    for expr in op.expressions_mut() {
        expr.walk_mut(&mut |e| {
            if let BoundExprKind::Subquery { subquery, .. } = &mut e.kind {
                // the subquery runs again for this table: it has no results yet
                let mut plan = subquery.plan.clone();
                renew_cte_scans(&mut plan, old, fresh);
                let raw = subquery.raw.clone().map(|mut raw| {
                    renew_cte_scans(&mut raw, old, fresh);
                    raw
                });
                *subquery = Arc::new(crate::planner::expression::BoundSubquery {
                    kind: subquery.kind,
                    plan,
                    raw,
                    correlated: subquery.correlated.clone(),
                    volatile: subquery.volatile,
                    error_on_multiple_rows: subquery.error_on_multiple_rows,
                    row: subquery.row,
                    results: Mutex::default(),
                });
            }
        });
    }
    for child in &mut op.children {
        renew_cte_scans(child, old, fresh);
    }
}

/// `LogicalOperator::EstimateCardinality`: the rows of the tables below, as the operators above
/// them do not reduce them.
fn base_cardinality(op: &LogicalOperator) -> u64 {
    match &op.kind {
        LogicalOperatorKind::Get { table, .. } => table.row_count() as u64,
        LogicalOperatorKind::ExpressionGet { expressions, .. } => expressions.len() as u64,
        LogicalOperatorKind::DummyScan { .. } => 1,
        LogicalOperatorKind::EmptyResult { .. } => 0,
        LogicalOperatorKind::Range { count, .. } => *count,
        LogicalOperatorKind::TopN { limit, .. } => (*limit).min(op.children.first().map_or(0, base_cardinality)),
        LogicalOperatorKind::Limit { limit: Some(limit), .. } => {
            (*limit).min(op.children.first().map_or(0, base_cardinality))
        }
        LogicalOperatorKind::Sample { options } => {
            let child = op.children.first().map_or(0, base_cardinality);
            let size = options.sample_size.parse::<f64>().unwrap_or(0.0);
            if options.is_percentage {
                ((child as f64) * size / 100.0).min(child as f64) as u64
            } else {
                (size as u64).min(child)
            }
        }
        _ => op.children.iter().map(base_cardinality).max().unwrap_or(1),
    }
}

/// `CreatePlan(LogicalProjection)` over a Parquet scan: the scan outputs only the columns read of it
/// (`projection_ids`), so a projection that emits just those in their order, directly over the scan
/// or through a LIMIT, is omitted. Gives the projection's child, the scan narrowed to those columns.
fn omitted_projection(op: &mut LogicalOperator) -> Option<LogicalOperator> {
    use crate::planner::expression::BoundExprKind;
    let LogicalOperatorKind::Projection { expressions, .. } = &op.kind else {
        return None;
    };
    if expressions.is_empty() || op.children.len() != 1 {
        return None;
    }
    let mut scan = &mut op.children[0];
    while matches!(scan.kind, LogicalOperatorKind::Limit { .. }) && scan.children.len() == 1 {
        scan = &mut scan.children[0];
    }
    let LogicalOperatorKind::ParquetScan { scan: data, .. } = &mut scan.kind else {
        return None;
    };
    let projected = data.projected.as_ref()?;
    if data.output.is_some() {
        return None;
    }
    let read: Vec<usize> = (0..projected.len()).filter(|&at| projected[at]).collect();
    let types = data.output_types();
    let forwards = read.len() == expressions.len()
        && expressions.iter().zip(&read).all(|(e, &at)| {
            matches!(e.kind, BoundExprKind::Reference(index) if index == at)
                && e.return_type == types[at]
                && e.return_type.collation() == types[at].collation()
        });
    if !forwards {
        return None;
    }
    Arc::make_mut(data).output = Some(read);
    Some(op.children.remove(0))
}

/// [`create_plan`] once the join filters are in place.
/// The aggregates C++ updates a state with for a run of rows at once (`GetStateClusterUpdateCallback`), which a
/// partitioned aggregate needs.
const CLUSTER_UPDATE_AGGREGATES: &[&str] = &[
    "count",
    "count_star",
    "min",
    "max",
    "first",
    "last",
    "any_value",
    "arbitrary",
    "sum",
    "sum_no_overflow",
    "product",
    "bit_and",
    "bit_or",
    "bit_xor",
];

/// `CanUsePartitionedAggregate`: one grouping set, no DISTINCT, aggregates of runs of rows, and groups that each
/// file of the scan below has one value of.
fn partitioned_aggregate(op: &LogicalOperator) -> bool {
    let LogicalOperatorKind::Aggregate {
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        ..
    } = &op.kind
    else {
        return false;
    };
    if groups.is_empty() || grouping_sets.len() > 1 || !grouping_functions.is_empty() {
        return false;
    }
    if aggregates
        .iter()
        .any(|a| a.distinct || !CLUSTER_UPDATE_AGGREGATES.contains(&a.function.name.as_str()))
    {
        return false;
    }
    let mut columns = Vec::with_capacity(groups.len());
    for group in groups {
        let crate::planner::expression::BoundExprKind::Reference(at) = group.kind else {
            return false;
        };
        columns.push(at);
    }
    op.children.len() == 1 && single_value_partitions(&op.children[0], columns)
}

/// `HasSingleValuePartitions`: whether each file of the scan below `op` has one value of its output columns
/// `columns`, followed through projections and filters (`MultiFileReader::GetPartitionInfo`: they are hive
/// partitions).
fn single_value_partitions(op: &LogicalOperator, columns: Vec<usize>) -> bool {
    use crate::planner::expression::BoundExprKind;
    match &op.kind {
        LogicalOperatorKind::Projection { expressions, .. } => {
            let mut below = Vec::with_capacity(columns.len());
            for column in columns {
                match expressions.get(column).map(|e| &e.kind) {
                    Some(BoundExprKind::Reference(at)) => below.push(*at),
                    _ => return false,
                }
            }
            op.children.len() == 1 && single_value_partitions(&op.children[0], below)
        }
        LogicalOperatorKind::Filter { .. } => {
            op.children.len() == 1 && single_value_partitions(&op.children[0], columns)
        }
        LogicalOperatorKind::ParquetScan { scan, .. } => columns.iter().all(|&column| {
            let at = match &scan.output {
                Some(output) => output.get(column).copied(),
                None => Some(column),
            };
            at.and_then(|at| scan.hive_column(at)).is_some()
        }),
        _ => false,
    }
}

/// `LogicalOperator::HasSideEffects`
fn has_side_effects(op: &LogicalOperator) -> bool {
    matches!(
        op.kind,
        LogicalOperatorKind::Insert { .. }
            | LogicalOperatorKind::Update { .. }
            | LogicalOperatorKind::Delete { .. }
            | LogicalOperatorKind::MergeInto { .. }
            | LogicalOperatorKind::CopyToFile { .. }
            | LogicalOperatorKind::CopyToParquet { .. }
            | LogicalOperatorKind::UserCopyTo { .. }
    ) || op.children.iter().any(has_side_effects)
}

/// `ContainsRecursiveCTE` of `CreatePlan(LogicalMaterializedCTE &)`
fn contains_recursive_cte(op: &LogicalOperator) -> bool {
    matches!(op.kind, LogicalOperatorKind::RecursiveCte { .. }) || op.children.iter().any(contains_recursive_cte)
}

/// `EstimateMaterializationSize`: the bytes of the rows of a CTE's definition, by its estimate.
fn materialization_size(definition: &LogicalOperator) -> u64 {
    let width: u64 = definition
        .types()
        .iter()
        .map(|ty| ty.physical_type().size().max(1) as u64)
        .fold(0, u64::saturating_add);
    base_cardinality(definition).saturating_mul(width)
}

fn create_physical(mut op: LogicalOperator) -> Box<dyn PhysicalOperator> {
    if matches!(op.kind, LogicalOperatorKind::ColumnSelect { .. }) {
        return create_column_select(op);
    }
    // `CreatePlan(LogicalMaterializedCTE &)`: what decides how the CTE hands out its rows
    let cte_fanout = matches!(op.kind, LogicalOperatorKind::MaterializedCte { .. }).then(|| {
        (
            !contains_recursive_cte(&op.children[0]) && !contains_recursive_cte(&op.children[1]),
            has_side_effects(&op.children[0]),
            materialization_size(&op.children[0]),
        )
    });
    if let LogicalOperatorKind::MaterializedCte { data, .. } = &mut op.kind {
        // each run of a plan has a table of its own, as copies of a plan can run at once
        let old = Arc::as_ptr(data);
        let fresh = Arc::new(Mutex::new(ColumnDataCollection::new(data.lock().types().to_vec())));
        *data = fresh.clone();
        renew_cte_scans(&mut op.children[1], old, &fresh);
    }
    if let Some(child) = omitted_projection(&mut op) {
        return create_physical(child);
    }
    let types = op.types();
    let partitioned = partitioned_aggregate(&op);
    // `CreatePlan(LogicalSample)`: a SYSTEM sample of rows keeps them at the rate of their number
    // to the child's estimated rows
    let child_cardinality = match &op.kind {
        LogicalOperatorKind::Sample { .. } => op.children.first().map_or(0, base_cardinality),
        _ => 0,
    };
    let mut children: Vec<Box<dyn PhysicalOperator>> = op.children.into_iter().map(create_physical).collect();
    match op.kind {
        LogicalOperatorKind::Get {
            table,
            column_ids,
            filters,
            zone_filters,
            optional_filters,
            projection,
            index_rows,
            sample,
            extracts,
            ..
        } => {
            // a Top-N's filter, whose boundary moves while the scan runs, skips no row groups here
            let all: Vec<_> = filters
                .iter()
                .filter(|f| !matches!(f.kind, crate::planner::expression::BoundExprKind::TopNFilter { .. }))
                .chain(&zone_filters)
                .chain(&optional_filters)
                .cloned()
                .collect();
            Box::new(PhysicalTableScan {
                table,
                column_ids,
                projection,
                types,
                filter: (!filters.is_empty()).then(|| crate::optimizer::conjunction_of(filters)),
                prune: (!all.is_empty()).then(|| crate::optimizer::conjunction_of(all)),
                index_rows,
                sample,
                extracts,
                rows_read: std::sync::atomic::AtomicU64::new(0),
                vector_prune: std::sync::OnceLock::new(),
                vector_zones: std::sync::OnceLock::new(),
            })
        }
        LogicalOperatorKind::CsvScan { scan, .. } => Box::new(PhysicalCsvScan { types, scan }),
        LogicalOperatorKind::JsonScan { scan, .. } => Box::new(json_scan::PhysicalJsonScan { types, scan }),
        LogicalOperatorKind::ParquetScan { scan, .. } => {
            // an optional filter only skips row groups (`OptionalFilter`): the rows are filtered elsewhere
            let filter = (!scan.filters.is_empty()).then(|| crate::optimizer::conjunction_of(scan.filters.clone()));
            // the join filters, which have no values yet, skip no row groups here
            let all: Vec<_> = scan
                .filters
                .iter()
                .filter(|f| {
                    !matches!(
                        f.kind,
                        crate::planner::expression::BoundExprKind::JoinFilter { .. }
                            | crate::planner::expression::BoundExprKind::TopNFilter { .. }
                    )
                })
                .chain(&scan.optional_filters)
                .cloned()
                .collect();
            let prune = (!all.is_empty()).then(|| crate::optimizer::conjunction_of(all));
            Box::new(parquet::PhysicalParquetScan {
                types,
                scan,
                filter,
                prune,
                logger: crate::logging::current_file_logger(),
                opened: Default::default(),
            })
        }
        LogicalOperatorKind::CopyToParquet { path, names, options } => Box::new(parquet::PhysicalCopyToParquet::new(
            types, path, names, options, children,
        )),
        LogicalOperatorKind::UserCopyTo { copy, .. } => Box::new(user_copy::PhysicalUserCopyTo::new(copy, children)),
        LogicalOperatorKind::CopyToFile {
            path,
            names,
            options,
            compression,
        } => Box::new(PhysicalCopyToFile::new(
            types,
            path,
            names,
            options,
            children,
            compression,
        )),
        LogicalOperatorKind::Range {
            start,
            increment,
            count,
            ..
        } => Box::new(PhysicalRange {
            types,
            start,
            increment,
            count,
        }),
        LogicalOperatorKind::CreateTableAs {
            schema,
            name,
            columns,
            on_conflict,
        } => {
            let types_of_columns: Vec<_> = columns.iter().map(|c| c.ty.clone()).collect();
            Box::new(PhysicalCreateTableAs {
                types,
                schema,
                table_name: name,
                columns,
                on_conflict,
                children,
                data: Mutex::new(pintail_common::column_data::ColumnDataCollection::new(types_of_columns)),
                written: Mutex::default(),
            })
        }
        LogicalOperatorKind::EmptyResult { .. } => Box::new(PhysicalEmptyResult { types }),
        LogicalOperatorKind::DummyScan { .. } => Box::new(PhysicalDummyScan { types }),
        LogicalOperatorKind::ChunkGet { chunks, .. } => Box::new(PhysicalChunkScan { types, chunks }),
        LogicalOperatorKind::UserTableScan { scan, .. } => Box::new(PhysicalUserTableScan { types, scan }),
        LogicalOperatorKind::ExpressionGet {
            expressions,
            function: None,
            ..
        } if constant_rows(&expressions, &types) => {
            // `CreatePlan(LogicalExpressionGet)`: rows of constants are a collection to scan (`PhysicalColumnDataScan`)
            let mut chunks = Vec::new();
            for rows in expressions.chunks(pintail_common::STANDARD_VECTOR_SIZE) {
                let mut columns: Vec<pintail_common::vector::Vector> = types
                    .iter()
                    .map(|ty| pintail_common::vector::Vector::new(ty.clone(), rows.len()))
                    .collect();
                for (row, expressions) in rows.iter().enumerate() {
                    for (column, expr) in columns.iter_mut().zip(expressions) {
                        let BoundExprKind::Constant(value) = &expr.kind else {
                            unreachable!("checked");
                        };
                        column
                            .set_value(row, value)
                            .expect("a constant fits a vector of its own type");
                    }
                }
                chunks.push(DataChunk::from_columns(columns, rows.len()));
            }
            Box::new(PhysicalChunkScan {
                types,
                chunks: Arc::new(chunks),
            })
        }
        LogicalOperatorKind::ExpressionGet { expressions, .. } => {
            Box::new(PhysicalExpressionScan { types, expressions })
        }
        LogicalOperatorKind::Filter { mut expressions } => {
            // several conditions all have to hold
            let condition = if expressions.len() == 1 {
                expressions.pop().unwrap()
            } else {
                crate::planner::expression::BoundExpr::new(
                    crate::planner::expression::BoundExprKind::Conjunction {
                        and: true,
                        children: expressions,
                    },
                    pintail_common::types::LogicalType::BOOLEAN,
                )
            };
            Box::new(PhysicalFilter {
                types,
                condition,
                children,
            })
        }
        LogicalOperatorKind::Aggregate {
            groups,
            aggregates,
            grouping_sets,
            grouping_functions,
            perfect_hash,
            ..
        } => match distinct_in_two_steps(&groups, &aggregates, &grouping_sets, &grouping_functions) {
            Some(argument) => {
                // the groups with each distinct value once, then the aggregates of those
                let mut inner_groups = groups.clone();
                inner_groups.push(argument.clone());
                let inner_types = inner_groups.iter().map(|g| g.return_type.clone()).collect();
                let inner = PhysicalAggregate::new(inner_types, inner_groups, Vec::new(), &[], &[], children);
                let outer_groups = groups
                    .iter()
                    .enumerate()
                    .map(|(i, g)| BoundExpr {
                        alias: g.alias.clone(),
                        ..BoundExpr::new(BoundExprKind::Reference(i), g.return_type.clone())
                    })
                    .collect();
                let value = BoundExpr {
                    alias: argument.alias.clone(),
                    ..BoundExpr::new(BoundExprKind::Reference(groups.len()), argument.return_type.clone())
                };
                let aggregates = aggregates
                    .into_iter()
                    .map(|a| BoundAggregate {
                        children: vec![value.clone()],
                        distinct: false,
                        ..a
                    })
                    .collect();
                Box::new(PhysicalAggregate::new(
                    types,
                    outer_groups,
                    aggregates,
                    &[],
                    &[],
                    vec![Box::new(inner)],
                ))
            }
            None => {
                let mut aggregate =
                    PhysicalAggregate::new(types, groups, aggregates, &grouping_sets, &grouping_functions, children);
                aggregate.perfect_hash = perfect_hash;
                aggregate.partitioned = partitioned;
                Box::new(aggregate)
            }
        },
        LogicalOperatorKind::Window { windows, .. } => window::plan(types, windows, children),
        LogicalOperatorKind::Pivot {
            group_count,
            pivot_values,
            aggregates,
            ..
        } => Box::new(pivot::PhysicalPivot::new(
            types,
            group_count,
            &pivot_values,
            &aggregates,
            children,
        )),
        LogicalOperatorKind::MatchRecognize { data, .. } => {
            Box::new(match_recognize::PhysicalMatchRecognize::new(types, data, children))
        }
        LogicalOperatorKind::Order { orders } => order_plan(orders, None, children.remove(0), None),
        LogicalOperatorKind::TopN {
            orders,
            limit,
            offset,
            dynamic,
        } => order_plan(orders, Some((limit, offset)), children.remove(0), dynamic),
        LogicalOperatorKind::Limit { limit, offset, failure } => Box::new(PhysicalLimit {
            types,
            children,
            remaining: Mutex::new((offset, limit)),
            failure: failure.map(|failure| failure.error),
        }),
        LogicalOperatorKind::LimitPercent { percent, offset } => {
            let data = Mutex::new(ColumnDataCollection::new(types.clone()));
            Box::new(PhysicalLimitPercent {
                types,
                percent,
                offset,
                children,
                data,
                buffered: temporary::Buffered::new(pintail_common::memory_tag::MemoryTag::ColumnData),
            })
        }
        LogicalOperatorKind::Sample { options } => {
            let rows = (options.method == pintail_parser::ast::SampleMethod::System && !options.is_percentage)
                .then(|| options.sample_size.parse::<f64>().unwrap_or(0.0) as u64);
            let mut sample = PhysicalSample::new(options, children.remove(0));
            if let Some(rows) = rows {
                sample.rate = if child_cardinality > 0 {
                    rows as f64 / child_cardinality as f64
                } else {
                    1.0
                };
                // the sample can keep more rows than asked for: a LIMIT stops at them
                let types = sample.types.clone();
                return Box::new(PhysicalLimit {
                    types,
                    children: vec![Box::new(sample)],
                    remaining: Mutex::new((0, Some(rows))),
                    failure: None,
                });
            }
            Box::new(sample)
        }
        // only the optimizer sees the boundary
        LogicalOperatorKind::SecureView {
            view_name,
            pushed_filters,
            ..
        } => Box::new(physical::PhysicalSecureView {
            types,
            view_name,
            pushed_filters,
            children,
        }),
        LogicalOperatorKind::Distinct { targets, orders, .. } => {
            let count = targets.len();
            let modifiers: Vec<_> = orders.iter().map(|o| o.modifiers).collect();
            let expressions = targets.into_iter().chain(orders.into_iter().map(|o| o.expr)).collect();
            let (child, mut keys, columns) = computed_targets(children.remove(0), expressions);
            let orders: Vec<_> = keys
                .split_off(count)
                .into_iter()
                .zip(modifiers)
                .map(|(expr, modifiers)| crate::planner::logical::BoundOrderByNode { modifiers, expr })
                .collect();
            drop_computed(Box::new(PhysicalDistinct::new(&keys, &orders, child)), columns)
        }
        LogicalOperatorKind::Delete {
            table,
            returning,
            row_id,
            ..
        } => Box::new(PhysicalDelete::new(types, children, table, returning, *row_id)),
        LogicalOperatorKind::Update {
            table,
            columns,
            returning,
            ..
        } => Box::new(PhysicalUpdate::new(types, children, table, columns, returning)),
        LogicalOperatorKind::MergeInto {
            table,
            actions,
            row_id,
            marker,
            returning,
            ..
        } => {
            let input = Mutex::new(ColumnDataCollection::new(children[0].types().to_vec()));
            let output = Mutex::new(ColumnDataCollection::new(types.clone()));
            Box::new(merge::PhysicalMergeInto {
                types,
                children,
                table,
                actions,
                row_id,
                marker,
                returning,
                input,
                output,
            })
        }
        LogicalOperatorKind::Union { .. } => Box::new(PhysicalUnion::new(types, children)),
        LogicalOperatorKind::RecursiveCte {
            union_all,
            working,
            recurring,
            key,
            recursive,
            ..
        } => Box::new(PhysicalRecursiveCte::new(
            types, children, union_all, working, recurring, key, *recursive,
        )),
        LogicalOperatorKind::WorkingTable { working, .. } => Box::new(PhysicalWorkingTable::new(types, working)),
        LogicalOperatorKind::CteRef { data, .. } => Box::new(PhysicalWorkingTable::new(types, data)),
        LogicalOperatorKind::MaterializedCte {
            name,
            table_index,
            data,
            ..
        } => {
            let mut cte = physical::PhysicalMaterializedCte::new(types, children, name, table_index, data);
            let (exchange, side_effects, estimated_size) = cte_fanout.expect("a materialized CTE");
            cte.exchange = exchange;
            cte.side_effects = side_effects;
            cte.estimated_size = estimated_size;
            Box::new(cte)
        }
        LogicalOperatorKind::DelimGet { delim, .. } => Box::new(PhysicalWorkingTable::new(types, delim)),
        LogicalOperatorKind::DelimJoin {
            join_type,
            conditions,
            predicate,
            delim,
            error_on_multiple_rows,
            ..
        } => Box::new(special_joins::PhysicalDelimJoin::new(
            types,
            join_type,
            conditions,
            predicate,
            delim,
            error_on_multiple_rows,
            children,
        )),
        LogicalOperatorKind::LateralJoin {
            join_type,
            right,
            bindings,
            correlated,
            predicate,
        } => Box::new(PhysicalLateralJoin {
            types,
            children,
            join_type,
            right: *right,
            bindings,
            correlated,
            predicate,
            results: Mutex::default(),
        }),
        LogicalOperatorKind::ExceptIntersect { except, all, keys, .. } => {
            Box::new(PhysicalExceptIntersect::new(types, children, except, all, keys))
        }
        LogicalOperatorKind::Unnest { expressions, .. } => Box::new(PhysicalUnnest {
            types,
            expressions,
            children,
        }),
        LogicalOperatorKind::ColumnSelect { .. } => unreachable!("create_column_select"),
        // `CreatePlan(LogicalProjection)`: a projection of the child's columns in their order is omitted
        LogicalOperatorKind::Projection { expressions, .. }
            if children[0].types().len() == expressions.len()
                && expressions.iter().enumerate().all(|(at, e)| {
                    matches!(e.kind, BoundExprKind::Reference(index) if index == at)
                        && e.return_type == children[0].types()[at]
                        && e.return_type.collation() == children[0].types()[at].collation()
                }) =>
        {
            children.remove(0)
        }
        LogicalOperatorKind::Projection { expressions, .. } => Box::new(PhysicalProjection {
            types,
            expressions,
            children,
        }),
        LogicalOperatorKind::CrossProduct => Box::new(join::PhysicalCrossProduct::new(types, children)),
        LogicalOperatorKind::Join {
            join_type,
            conditions,
            predicate,
            algorithm,
        } => Box::new(join::PhysicalJoin::for_algorithm(
            types, join_type, conditions, predicate, algorithm, children,
        )),
        LogicalOperatorKind::AsOfJoin {
            join_type,
            conditions,
            left,
            op,
            right,
            predicate,
        } => Box::new(special_joins::PhysicalAsOfJoin {
            types,
            join_type,
            conditions,
            inequality: (left, op, right),
            predicate,
            children,
            build: Mutex::default(),
        }),
        LogicalOperatorKind::PositionalJoin => Box::new(special_joins::PhysicalPositionalJoin {
            types,
            children,
            rows: Mutex::default(),
            position: Mutex::default(),
        }),
        LogicalOperatorKind::MarkJoin {
            conditions, predicate, ..
        } if !conditions.is_empty() => Box::new(join::PhysicalJoin::new(
            types,
            pintail_parser::ast::JoinType::Mark,
            conditions,
            predicate,
            children,
        )),
        LogicalOperatorKind::MarkJoin { predicate, .. } => {
            Box::new(special_joins::PhysicalMarkJoin::new(types, predicate, children))
        }
        LogicalOperatorKind::Insert {
            table,
            column_index_map,
            returning,
            on_conflict,
            ..
        } => {
            let empty = || Mutex::new(ColumnDataCollection::new(table.types()));
            let (pending, output) = (empty(), empty());
            Box::new(PhysicalInsert {
                types,
                column_index_map,
                children: std::mem::take(&mut children),
                inserted: Mutex::new(0),
                first_new_row: Mutex::new(None),
                returning,
                on_conflict: on_conflict.map(|action| *action),
                pending,
                output,
                table,
                batches: Default::default(),
            })
        }
        LogicalOperatorKind::CreateTable {
            schema,
            name,
            columns,
            generated,
            constraints,
            on_conflict,
            type_dependencies,
        } => Box::new(PhysicalCreateTable {
            types,
            schema,
            table_name: name,
            columns,
            generated,
            constraints,
            on_conflict,
            type_dependencies,
        }),
    }
}

/// A pipeline (`Pipeline`): chunks flow from the source through the operators into the sink.
/// Several pipelines can feed one sink, and only the last of them finishes it.
struct Pipeline<'a> {
    source: &'a dyn PhysicalOperator,
    operators: Vec<&'a dyn PhysicalOperator>,
    sink: &'a dyn PhysicalOperator,
    /// which of the sink's children this pipeline comes from
    input: usize,
    /// the last pipeline of this input of the sink
    finish_input: bool,
    finalize: bool,
}

impl Pipeline<'_> {
    /// Pushes `chunk` through the operators from `index` on, into `sink`, as many times as each
    /// operator has output for it (`PipelineExecutor::Execute`).
    fn push_into(
        &self,
        chunk: DataChunk,
        index: usize,
        states: &mut [OperatorState],
        sink: &mut dyn FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        interrupt::check()?;
        let profiler = profiler::current();
        let Some(op) = self.operators.get(index) else {
            let (result, time) = profiler::timed(profiler.as_deref(), || sink(&chunk));
            if let Some(profiler) = &profiler {
                profiler.add_time(self.sink, time);
            }
            return result;
        };
        loop {
            let (result, time) =
                profiler::timed(profiler.as_deref(), || op.execute_stateful(&chunk, &mut states[index]));
            let (output, result) = result?;
            if let Some(profiler) = &profiler {
                profiler.record(*op, time, &output, false);
            }
            self.push_into(output, index + 1, states, sink)?;
            // A finished operator wants no more input, which only stops what feeds it: the
            // operators above it still emit the output of the rows it already passed on.
            let finished = self.operators[index + 1..].iter().any(|op| op.is_finished());
            if result == OperatorResult::NeedMoreInput || finished {
                return Ok(());
            }
        }
    }

    fn is_finished(&self) -> bool {
        self.operators.iter().any(|op| op.is_finished())
    }

    fn operator_states(&self) -> Vec<OperatorState> {
        self.operators.iter().map(|op| op.operator_state()).collect()
    }

    /// `PipelineExecutor::FinishProcessing`: what the operators hold back goes on up, into `sink`.
    fn finish_operators(
        &self,
        states: &mut [OperatorState],
        sink: &mut dyn FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        for index in 0..self.operators.len() {
            while !self.is_finished()
                && let Some(chunk) = self.operators[index].final_execute(&mut states[index])?
            {
                self.push_into(chunk, index + 1, states, sink)?;
            }
        }
        Ok(())
    }

    /// Pushes a chunk of a CTE's rows through the pipelines of its direct consumers that still want
    /// rows, each into `sink` (`PipelineBroadcastExchange::Push` to direct consumers).
    fn push_direct(
        direct: &[&Pipeline<'_>],
        states: &mut [Vec<OperatorState>],
        chunk: &DataChunk,
        sink: &mut dyn FnMut(usize, &Pipeline<'_>, &DataChunk) -> Result<()>,
    ) -> Result<()> {
        let profiler = profiler::current();
        for (position, (consumer, states)) in direct.iter().zip(states.iter_mut()).enumerate() {
            if consumer.is_finished() {
                continue;
            }
            if let Some(profiler) = &profiler {
                profiler.record(consumer.source, std::time::Duration::ZERO, chunk, false);
            }
            consumer.push_into(chunk.clone(), 0, states, &mut |chunk| sink(position, consumer, chunk))?;
        }
        Ok(())
    }

    /// Whether the CTE this pipeline sinks into can stop: none of its rows are kept, and every
    /// consumer it pushes into is finished (`STOP_WHEN_UNCONSUMED`).
    fn unconsumed(&self, direct: &[&Pipeline<'_>]) -> bool {
        !direct.is_empty()
            && self
                .sink
                .as_materialized_cte()
                .is_some_and(|cte| !cte.side_effects && !cte.store.load(Ordering::Relaxed))
            && direct.iter().all(|consumer| consumer.is_finished())
    }

    /// What threads can read, if the whole pipeline can run on them.
    fn parallel_source(&self, threads: usize) -> Option<(SharedSourceState, usize)> {
        if threads < 2
            || !self.sink.parallel_sink_input(self.input)
            || !self.operators.iter().all(|op| op.parallel_operator())
        {
            return None;
        }
        self.source.parallel_source()
    }

    /// `TaskScheduler`: threads claim morsels of the source, and each sinks on its own. Each thread
    /// pushes the rows too through the `direct` consumers of the CTE this pipeline sinks into, with
    /// states of its own; their batches follow those of pipeline `me`.
    fn run_parallel(
        &self,
        threads: usize,
        shared: SharedSourceState,
        morsels: usize,
        direct: &[&Pipeline<'_>],
        me: usize,
    ) -> Result<()> {
        let base = me << 40;
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let error = Mutex::new(None);
        let memory = temporary::current();
        let query_profiler = profiler::current();
        let interrupt = interrupt::state();
        let worker = || -> Result<()> {
            let mut local = self.sink.local_sink_state_input(self.input);
            let mut states: Vec<OperatorState> = self.operators.iter().map(|op| op.operator_state()).collect();
            let mut consumer_locals: Vec<LocalSinkState> =
                direct.iter().map(|d| d.sink.local_sink_state_input(d.input)).collect();
            let mut consumer_states: Vec<Vec<OperatorState>> = direct.iter().map(|d| d.operator_states()).collect();
            while !failed.load(Ordering::Relaxed) && !self.unconsumed(direct) {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= morsels {
                    break;
                }
                let profiler = profiler::current();
                let mut started = profiler.as_ref().map(|_| std::time::Instant::now());
                self.source.parallel_chunks(&shared, index, &mut |chunk| {
                    if let (Some(profiler), Some(started)) = (&profiler, started) {
                        profiler.record(self.source, started.elapsed(), &chunk, profiler::is_scan(self.source));
                    }
                    self.push_into(chunk, 0, &mut states, &mut |chunk| {
                        self.sink.sink_local_input(self.input, &mut local, index, chunk)?;
                        Self::push_direct(direct, &mut consumer_states, chunk, &mut |position, d, chunk| {
                            d.sink
                                .sink_local_input(d.input, &mut consumer_locals[position], base + index, chunk)
                        })
                    })?;
                    if started.is_some() {
                        started = Some(std::time::Instant::now());
                    }
                    Ok(())
                })?;
                self.sink.batch_done_local(&mut local, index)?;
                for (d, consumer_local) in direct.iter().zip(consumer_locals.iter_mut()) {
                    d.sink.batch_done_local(consumer_local, base + index)?;
                }
            }
            // what the consumers' operators hold back, as a batch after all others of this thread
            let last = base + morsels;
            for ((d, mut consumer_local), mut consumer_states) in
                direct.iter().zip(consumer_locals).zip(consumer_states)
            {
                d.finish_operators(&mut consumer_states, &mut |chunk| {
                    d.sink.sink_local_input(d.input, &mut consumer_local, last, chunk)
                })?;
                d.sink.batch_done_local(&mut consumer_local, last)?;
                d.sink.combine_local_input(d.input, consumer_local)?;
            }
            self.sink.combine_local_input(self.input, local)
        };
        workers::scoped(threads.min(morsels), |_| {
            let run = || {
                interrupt::with_state(interrupt.clone(), || {
                    temporary::with_memory(Arc::clone(&memory), worker)
                })
            };
            if let Err(failure) = profiler::with_profiler(query_profiler.clone(), run) {
                failed.store(true, Ordering::Relaxed);
                error.lock().get_or_insert(failure);
            }
        });
        if let Some(profiler) = &query_profiler {
            profiler.set_rows_scanned(self.source);
        }
        error.into_inner().map_or(Ok(()), Err)
    }

    /// `PipelineExecutor::Execute` + `PipelineFinishEvent` of pipeline `me` of `pipelines`. A direct
    /// consumer of a CTE got its rows from the CTE's pipelines, and only finishes.
    fn run(
        &self,
        threads: usize,
        me: usize,
        pipelines: &[Pipeline<'_>],
        schedule: &cte_fanout::Schedule,
    ) -> Result<()> {
        let direct: Vec<&Pipeline<'_>> = schedule.direct[me].iter().map(|&j| &pipelines[j]).collect();
        if schedule.fed[me] {
            // fed by the CTE's pipelines
        } else if let Some((shared, morsels)) = self.parallel_source(threads) {
            self.run_parallel(threads, shared, morsels, &direct, me)?;
        } else {
            let mut state = self.source.source_state();
            let mut operator_states = self.operator_states();
            let mut consumer_states: Vec<Vec<OperatorState>> = direct.iter().map(|d| d.operator_states()).collect();
            let mut sink = |chunk: &DataChunk| -> Result<()> {
                self.sink.sink_input(self.input, chunk)?;
                Self::push_direct(&direct, &mut consumer_states, chunk, &mut |_, d, chunk| {
                    d.sink.sink_input(d.input, chunk)
                })
            };
            let profiler = profiler::current();
            loop {
                let (chunk, time) = profiler::timed(profiler.as_deref(), || self.source.get_data(&mut state));
                let Some(chunk) = chunk? else { break };
                if let Some(profiler) = &profiler {
                    profiler.record(self.source, time, &chunk, profiler::is_scan(self.source));
                }
                self.push_into(chunk, 0, &mut operator_states, &mut sink)?;
                if self.is_finished() || self.unconsumed(&direct) {
                    break;
                }
            }
            if let Some(profiler) = &profiler {
                profiler.set_rows_scanned(self.source);
            }
            self.finish_operators(&mut operator_states, &mut sink)?;
            for (d, mut states) in direct.iter().zip(consumer_states) {
                d.finish_operators(&mut states, &mut |chunk| d.sink.sink_input(d.input, chunk))?;
            }
        }
        if self.finish_input {
            self.sink.finish_input(self.input)?;
        }
        if self.finalize {
            self.sink.finalize()?;
        }
        Ok(())
    }
}

/// Whether the rows of an expression get are constants of its types (`PhysicalExpressionScan::IsFoldable`, of what
/// the binder folded already).
fn constant_rows(rows: &[Vec<BoundExpr>], types: &[pintail_common::types::LogicalType]) -> bool {
    !rows.is_empty()
        && rows.iter().all(|row| {
            row.len() == types.len()
                && row.iter().zip(types).all(
                    |(expr, ty)| matches!(&expr.kind, BoundExprKind::Constant(value) if value.logical_type() == ty),
                )
        })
}

/// `MetaPipeline::Build` / `PhysicalOperator::BuildPipelines`: collects, children first, the
/// pipelines that feed `sink` and the ones they depend on.
fn build_pipelines<'a>(sink: &'a dyn PhysicalOperator, pipelines: &mut Vec<Pipeline<'a>>) {
    for input in sink.sink_children() {
        let mut operators = Vec::new();
        let mut current = sink.children()[input].as_ref();
        // walk down through the streaming operators to this pipeline's source
        while !current.is_source() {
            operators.push(current);
            if current.is_sink() {
                // a join: its build side runs first
                build_pipelines(current, pipelines);
            }
            current = current.children()[0].as_ref();
        }
        if current.is_sink() {
            // the source is also a sink (e.g. INSERT): its own input pipeline runs first
            build_pipelines(current, pipelines);
        }
        operators.reverse();
        // the rows of RIGHT and FULL joins that nothing matched go through the operators above them
        let unmatched: Vec<Pipeline<'a>> = operators
            .iter()
            .enumerate()
            .filter(|(_, op)| op.has_unmatched_source())
            .map(|(position, op)| Pipeline {
                source: *op,
                operators: operators[position + 1..].to_vec(),
                sink,
                input,
                finish_input: false,
                finalize: false,
            })
            .collect();
        pipelines.push(Pipeline {
            source: current,
            operators,
            sink,
            input,
            finish_input: false,
            finalize: false,
        });
        pipelines.extend(unmatched);
        pipelines.last_mut().expect("just added").finish_input = true;
    }
    pipelines.last_mut().expect("just added").finalize = true;
}

/// Runs a plan with resolved column bindings, and returns its rows.
/// The argument of aggregates that are all DISTINCT on the same one, with nothing else that keeps
/// rows apart, which can then run as a grouping by the groups and the argument and then the
/// aggregates without DISTINCT over that: what DISTINCT keeps apart keeps no thread from the work.
pub fn distinct_in_two_steps(
    groups: &[BoundExpr],
    aggregates: &[BoundAggregate],
    grouping_sets: &[BTreeSet<usize>],
    grouping_functions: &[Vec<usize>],
) -> Option<BoundExpr> {
    let all_groups = grouping_sets.is_empty() || (grouping_sets.len() == 1 && grouping_sets[0].len() == groups.len());
    if !all_groups || !grouping_functions.is_empty() || !groups.iter().all(physical::parallel_expression) {
        return None;
    }
    let argument = aggregates.first()?.children.first()?;
    let same = |a: &BoundAggregate| {
        a.distinct
            && a.filter.is_none()
            && a.order_by.is_empty()
            && a.distinct_key.is_none()
            && a.distinct_order.is_empty()
            && a.children.len() == 1
            && format!("{:?}", a.children[0]) == format!("{argument:?}")
    };
    (aggregates.iter().all(same) && physical::parallel_expression(argument)).then(|| argument.clone())
}

/// What `PhysicalPlanGenerator::CreatePlan` refuses of a logical plan, which nothing before it does: a plan that is
/// only exported (`EXPLAIN (SQL)`) never gets here.
pub fn check_plan(op: &LogicalOperator) -> Result<()> {
    if let LogicalOperatorKind::Sample { options } = &op.kind
        && options.method == pintail_parser::ast::SampleMethod::Bernoulli
        && !options.is_percentage
    {
        // `CreatePlan(LogicalSample &)`
        return Err(pintail_common::Error::new(
            pintail_common::ErrorKind::Parser,
            format!(
                "Sample method {} cannot be used with a discrete sample count, either switch to reservoir sampling \
                 or use a sample_size",
                options.method.name()
            ),
        ));
    }
    op.children.iter().try_for_each(check_plan)
}

pub fn run_plan(plan: LogicalOperator) -> Result<ColumnDataCollection> {
    check_plan(&plan)?;
    let collector = PhysicalResultCollector::new(create_plan(plan));
    // what the statement runs on its own (e.g. statistics) is not part of its profile
    profiler::with_profiler(None, || execute_plan(&collector))?;
    Ok(collector.result.into_inner())
}

/// [`run_plan`] for a plan that is part of the query, on as many threads as the query has.
pub fn run_plan_on_threads(plan: LogicalOperator) -> Result<ColumnDataCollection> {
    check_plan(&plan)?;
    let collector = PhysicalResultCollector::new(create_plan(plan));
    let threads = temporary::current().threads();
    profiler::with_profiler(None, || execute_plan_with(&collector, threads))?;
    Ok(collector.result.into_inner())
}

/// `Executor::Initialize` + `Execute`: runs a plan whose root is a sink.
pub fn execute_plan(root: &dyn PhysicalOperator) -> Result<()> {
    execute_plan_with(root, 1)
}

/// [`execute_plan`], with up to `threads` threads for each pipeline that can use them.
pub fn execute_plan_with(root: &dyn PhysicalOperator, threads: usize) -> Result<()> {
    let mut pipelines = Vec::new();
    build_pipelines(root, &mut pipelines);
    let schedule = cte_fanout::select(&pipelines);
    for &index in &schedule.order {
        pipelines[index].run(threads, index, &pipelines, &schedule)?;
    }
    Ok(())
}

pub(crate) use pintail_common::prefetch;
