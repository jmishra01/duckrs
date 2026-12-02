// Ported from duckdb/src/optimizer/aggregate_function_rewriter.cpp and
// duckdb/src/planner/expression_nullability.cpp @ rust-port-baseline
//
//! `AggregateFunctionRewriter`: aggregates that are cheaper as others, with a projection above the
//! aggregate that computes what the original gave:
//! - `avg(x)` as `sum(x) / count(x)`, which an ungrouped aggregate always takes, and a grouped one
//!   when it can share the sum or the count with another aggregate;
//! - `sum(x + C)` of integers, ungrouped, as `sum(x) + C * count(x)`;
//! - `list(x ORDER BY x)` as `list_sort(list(x), ...)`.
//!
//! Before those, the direct rewrites of the aggregate functions themselves (`TryDirectAggregateRewrite`):
//! `first`, `last` and `any_value` with an ORDER BY as `arg_min_null`, `arg_max_null` and `arg_min` of a sort key
//! (`RewriteOrderedFirst` of duckdb/src/function/aggregate/distributive/first_last_any.cpp).

use super::common_subplan::{max_table_index, visit_bindings};
use crate::execution::expression_executor::try_evaluate_scalar;
use crate::function::BuiltinFunctions;
use crate::function::binder::{bind_aggregate_function, bind_scalar_function};
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind, BoundOperator, ColumnBinding};
use crate::planner::logical::{COLUMN_IDENTIFIER_ROW_ID, LogicalOperator, LogicalOperatorKind as K};
use pintail_common::sort_key::{NullOrder, OrderType};
use pintail_common::types::{LogicalType, LogicalTypeId};
use pintail_common::value::Value;
use pintail_parser::ast::{ComparisonOp, JoinType};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq)]
enum Rule {
    Avg,
    Sum,
    List,
}

/// What a rewritten aggregate needs to give its original result back.
struct RewriteInfo {
    count_index: usize,
    additional: Vec<BoundExpr>,
}

/// Runs the pass over a plan; `common_aggregate` and `statistics` say whether those passes run.
pub fn rewrite(mut plan: LogicalOperator, common_aggregate: bool, statistics: bool) -> LogicalOperator {
    rewrite_aggregate_callbacks(&mut plan);
    let mut next = max_table_index(&plan) + 1;
    for rule in [Rule::Avg, Rule::Sum, Rule::List] {
        let root = plan.clone();
        let mut rewriter = Rewriter {
            rule,
            next: &mut next,
            root: &root,
            common_aggregate,
            statistics,
        };
        rewriter.optimize(&mut plan);
    }
    plan
}

struct Rewriter<'a> {
    rule: Rule,
    next: &'a mut usize,
    root: &'a LogicalOperator,
    common_aggregate: bool,
    statistics: bool,
}

impl Rewriter<'_> {
    /// Rewrites the aggregates at and below `op`, and gives the columns they moved to.
    fn optimize(&mut self, op: &mut LogicalOperator) -> HashMap<ColumnBinding, ColumnBinding> {
        let mut map = HashMap::new();
        for child in &mut op.children {
            map.extend(self.optimize(child));
        }
        if !map.is_empty() {
            visit_bindings(&mut op.kind, &mut |binding, depth| {
                if depth == 0
                    && let Some(new) = map.get(binding)
                {
                    *binding = *new;
                }
            });
        }
        // the columns of these are their own
        if matches!(
            op.kind,
            K::Union { .. } | K::ExceptIntersect { .. } | K::MaterializedCte { .. } | K::Projection { .. }
        ) {
            map.clear();
        }
        if matches!(op.kind, K::Aggregate { .. }) {
            map.extend(self.rewrite_aggregates(op));
        }
        map
    }

    fn should_skip(&self, op: &LogicalOperator) -> bool {
        let K::Aggregate {
            groups,
            grouping_functions,
            ..
        } = &op.kind
        else {
            return true;
        };
        match self.rule {
            Rule::Avg => !grouping_functions.is_empty(),
            Rule::Sum => !groups.is_empty(),
            Rule::List => false,
        }
    }

    /// The rule's matcher: whether it applies to the aggregate.
    fn matches(&self, aggregate: &BoundAggregate) -> bool {
        let plain = aggregate.filter.is_none()
            && aggregate.order_by.is_empty()
            && !aggregate.distinct
            && aggregate.function.export.is_none();
        match self.rule {
            Rule::Avg => {
                plain
                    && aggregate.function.name == "avg"
                    && aggregate.return_type.is_numeric()
                    && matches!(aggregate.children.as_slice(), [child] if child.return_type.is_numeric() && !child.is_volatile())
            }
            Rule::Sum => plain && aggregate.function.name == "sum" && sum_addition(aggregate).is_some(),
            // `OrderedAggregateMatcher`: list(x ORDER BY x)
            Rule::List => {
                aggregate.function.name == "list"
                    && aggregate.function.export.is_none()
                    && matches!(aggregate.children.as_slice(), [child] if !child.is_volatile())
                    && aggregate.order_by.len() == 1
                    && equals(&aggregate.order_by[0].0, &aggregate.children[0])
            }
        }
    }

    /// `AvgRewriteRule::ShouldRewrite`.
    fn should_rewrite(&self, op: &LogicalOperator, at: usize) -> bool {
        if self.rule != Rule::Avg {
            return true;
        }
        let K::Aggregate { groups, aggregates, .. } = &op.kind else {
            return false;
        };
        if groups.is_empty() {
            return true;
        }
        if !self.common_aggregate {
            return false;
        }
        let expr = &aggregates[at];
        let child = &expr.children[0];
        let (Some(sum), Some(count)) = (
            bind_aggregate("sum", child.clone()),
            bind_aggregate("count", child.clone()),
        ) else {
            return false;
        };
        let is_not_null = |input: &BoundExpr| match &input.kind {
            BoundExprKind::Constant(value) => !value.is_null(),
            _ => is_not_null(&op.children[0], input, self.root),
        };
        let can_share_count = self.statistics && is_not_null(child);
        for (index, other) in aggregates.iter().enumerate() {
            // identical averages share their state already
            if index == at || aggregate_equals(expr, other) {
                continue;
            }
            if aggregate_equals(&sum, other) || aggregate_equals(&count, other) {
                return true;
            }
            if !can_share_count || other.children.iter().any(BoundExpr::is_volatile) {
                continue;
            }
            let plain = other.filter.is_none() && other.order_by.is_empty() && !other.distinct;
            let counts = plain && matches!(other.function.name.as_str(), "count" | "count_star");
            let averages = plain && other.function.name == "avg";
            if !counts && !averages {
                continue;
            }
            if other.children.is_empty() || (other.children.len() == 1 && is_not_null(&other.children[0])) {
                return true;
            }
        }
        false
    }

    /// `Rewrite`: changes the aggregate, and gives what to count, if anything.
    fn rewrite(&self, aggregate: &mut BoundAggregate, additional: &mut Vec<BoundExpr>) -> Option<Option<BoundExpr>> {
        match self.rule {
            Rule::Avg => {
                let child = aggregate.children[0].clone();
                *aggregate = bind_aggregate("sum", child.clone())?;
                Some(Some(child))
            }
            Rule::Sum => {
                let (constant, main) = sum_addition(aggregate)?;
                let sum = bind_aggregate("sum", main.clone())?;
                if sum.return_type != aggregate.return_type {
                    return None;
                }
                *aggregate = sum;
                additional.push(constant);
                Some(Some(main))
            }
            Rule::List => {
                let (_, modifiers) = aggregate.order_by[0].clone();
                let sense = match modifiers.order {
                    OrderType::Ascending => "ASCENDING",
                    OrderType::Descending => "DESCENDING",
                };
                let nulls = match modifiers.nulls {
                    NullOrder::NullsFirst => "NULLS_FIRST",
                    NullOrder::NullsLast => "NULLS_LAST",
                };
                additional.push(BoundExpr::constant(Value::varchar(sense)));
                additional.push(BoundExpr::constant(Value::varchar(nulls)));
                aggregate.order_by.clear();
                Some(None)
            }
        }
    }

    /// `CreateProjectionExpression`: the original result from the new aggregate and its count.
    fn projection_expression(
        &self,
        aggregate_type: &LogicalType,
        aggregate_ref: BoundExpr,
        mut additional: Vec<BoundExpr>,
    ) -> Option<BoundExpr> {
        match self.rule {
            Rule::Avg => {
                let count = additional.pop()?;
                let _ = aggregate_type;
                bind_scalar("/", vec![aggregate_ref, count])
            }
            Rule::Sum => {
                let count = additional.pop()?;
                let constant = additional.pop()?;
                let multiply = bind_scalar(
                    "*",
                    vec![
                        count.cast_to(aggregate_type, false),
                        constant.cast_to(aggregate_type, false),
                    ],
                )?;
                bind_scalar("+", vec![aggregate_ref, multiply])
            }
            Rule::List => {
                let nulls = additional.remove(1);
                let sense = additional.remove(0);
                bind_scalar("list_sort", vec![aggregate_ref, sense, nulls])
            }
        }
    }

    /// `RewriteAggregates`: the rewritten aggregates and the projection above them.
    fn rewrite_aggregates(&mut self, op: &mut LogicalOperator) -> HashMap<ColumnBinding, ColumnBinding> {
        let mut map = HashMap::new();
        if self.should_skip(op) {
            return map;
        }
        let K::Aggregate { aggregates, .. } = &op.kind else {
            return map;
        };
        let aggregate_count = aggregates.len();
        // the types the operators above see
        let original_types: Vec<LogicalType> = aggregates.iter().map(|a| a.return_type.clone()).collect();
        let candidates: Vec<usize> = (0..aggregate_count)
            .filter(|&i| self.matches(&aggregates[i]) && self.should_rewrite(op, i))
            .collect();
        let mut rewrites: HashMap<usize, RewriteInfo> = HashMap::new();
        let K::Aggregate { aggregates, .. } = &mut op.kind else {
            unreachable!()
        };
        for i in candidates {
            let mut rewritten = aggregates[i].clone();
            let mut additional = Vec::new();
            let Some(count_argument) = self.rewrite(&mut rewritten, &mut additional) else {
                continue;
            };
            // `count(x)`, or `count_star()` without an argument
            let count = match count_argument {
                Some(argument) => bind_aggregate("count", argument),
                None => BuiltinFunctions::get()
                    .aggregate("count_star")
                    .and_then(|set| bind_aggregate_function(set, Vec::new(), None, false).ok()),
            };
            let Some(count) = count else {
                continue;
            };
            aggregates[i] = rewritten;
            rewrites.insert(
                i,
                RewriteInfo {
                    count_index: aggregates.len(),
                    additional,
                },
            );
            aggregates.push(count);
        }
        if rewrites.is_empty() {
            return map;
        }
        let K::Aggregate {
            group_index,
            aggregate_index,
            groupings_index,
            groups,
            aggregates,
            grouping_functions,
            ..
        } = &op.kind
        else {
            unreachable!()
        };
        let projection_index = *self.next;
        *self.next += 1;
        let mut expressions = Vec::new();
        for (at, group) in groups.iter().enumerate() {
            let binding = ColumnBinding::new(*group_index, at);
            map.insert(binding, ColumnBinding::new(projection_index, at));
            expressions.push(BoundExpr::column_ref(binding, group.return_type.clone(), ""));
        }
        for i in 0..aggregate_count {
            let binding = ColumnBinding::new(*aggregate_index, i);
            map.insert(binding, ColumnBinding::new(projection_index, groups.len() + i));
            let aggregate_ref = BoundExpr::column_ref(binding, aggregates[i].return_type.clone(), "");
            let Some(info) = rewrites.remove(&i) else {
                expressions.push(aggregate_ref);
                continue;
            };
            let count_binding = ColumnBinding::new(*aggregate_index, info.count_index);
            let count_ref = BoundExpr::column_ref(count_binding, aggregates[info.count_index].return_type.clone(), "");
            let mut additional = info.additional;
            additional.push(count_ref);
            let original_type = &original_types[i];
            let expr = self
                .projection_expression(original_type, aggregate_ref, additional)
                .expect("the functions of the rewrite bind");
            expressions.push(if expr.return_type == *original_type {
                expr
            } else {
                expr.cast_to(original_type, false)
            });
        }
        for at in 0..grouping_functions.len() {
            let binding = ColumnBinding::new(*groupings_index, at);
            map.insert(
                binding,
                ColumnBinding::new(projection_index, groups.len() + aggregate_count + at),
            );
            expressions.push(BoundExpr::column_ref(binding, LogicalType::BIGINT, ""));
        }
        let aggregate = std::mem::replace(op, LogicalOperator::new(K::CrossProduct, Vec::new()));
        *op = LogicalOperator::new(
            K::Projection {
                table_index: projection_index,
                expressions,
            },
            vec![aggregate],
        );
        map
    }
}

/// `SUM(x + C)` of small integers: the constant and `x`.
fn sum_addition(aggregate: &BoundAggregate) -> Option<(BoundExpr, BoundExpr)> {
    let [child] = aggregate.children.as_slice() else {
        return None;
    };
    let BoundExprKind::Function { function, children, .. } = &child.kind else {
        return None;
    };
    if function.name != "+" || children.len() != 2 || !child.return_type.is_integral() {
        return None;
    }
    let small = |ty: &LogicalType| {
        matches!(
            ty.id(),
            LogicalTypeId::TinyInt
                | LogicalTypeId::SmallInt
                | LogicalTypeId::Integer
                | LogicalTypeId::BigInt
                | LogicalTypeId::UTinyInt
                | LogicalTypeId::USmallInt
                | LogicalTypeId::UInteger
                | LogicalTypeId::UBigInt
        )
    };
    let constant_at = children
        .iter()
        .position(|c| matches!(c.kind, BoundExprKind::Constant(_)))?;
    let (constant, main) = (&children[constant_at], &children[1 - constant_at]);
    (small(&constant.return_type) && small(&main.return_type) && !main.is_volatile())
        .then(|| (constant.clone(), main.clone()))
}

/// `Optimizer::LowerMandatoryAggregateRewrites` of the frequency aggregates (`FrequencyAggregateRewrite`): `histogram`,
/// `mode` and `entropy` of a value are aggregates of how often each value occurs, so a GROUP BY of the groups and the
/// value counts the rows (`count_star()`), and an aggregate over those counts finishes them; a projection computes
/// the results. The aggregates of a GROUP BY share these stages when they read the same value under the same filter
/// (`TryMergeRewrite`). A GROUP BY with other aggregates beside them, which C++ splits into branches over a CTE of
/// its input, is left as it is.
pub(super) fn lower_frequency_rewrites(mut plan: LogicalOperator) -> LogicalOperator {
    let mut next = max_table_index(&plan) + 1;
    lower_frequency(&mut plan, &mut next);
    plan
}

fn lower_frequency(op: &mut LogicalOperator, next: &mut usize) -> HashMap<ColumnBinding, ColumnBinding> {
    let mut map = HashMap::new();
    for child in &mut op.children {
        map.extend(lower_frequency(child, next));
    }
    if !map.is_empty() {
        visit_bindings(&mut op.kind, &mut |binding, depth| {
            if depth == 0
                && let Some(new) = map.get(binding)
            {
                *binding = *new;
            }
        });
    }
    if matches!(
        op.kind,
        K::Union { .. } | K::ExceptIntersect { .. } | K::MaterializedCte { .. } | K::Projection { .. }
    ) {
        map.clear();
    }
    if matches!(op.kind, K::Aggregate { .. })
        && let Some(rewritten) = frequency_rewrite(op, next)
    {
        map.extend(rewritten);
    }
    map
}

/// Which frequency aggregate an aggregate is: its finalize, whether it skips NULLs and whether it keeps the order.
#[derive(Clone, Copy, PartialEq)]
enum Frequency {
    Histogram,
    Mode,
    Entropy,
}

fn frequency_kind(aggregate: &BoundAggregate) -> Option<Frequency> {
    // `ShouldRewrite`: a state that is exported is not rewritten
    if aggregate.function.export.is_some() || aggregate.children.len() != 1 {
        return None;
    }
    match aggregate.function.name.as_str() {
        "histogram" => Some(Frequency::Histogram),
        "mode" => Some(Frequency::Mode),
        "entropy" => Some(Frequency::Entropy),
        _ => None,
    }
}

/// `MultiStageAggregateRewriter::TryRewrite` with one rewrite set (`CreateRewriteBranch`): the GROUP BY as its two
/// stages and a projection, and where the columns of the GROUP BY went.
fn frequency_rewrite(op: &mut LogicalOperator, next: &mut usize) -> Option<HashMap<ColumnBinding, ColumnBinding>> {
    let K::Aggregate {
        group_index,
        aggregate_index,
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        ..
    } = &op.kind
    else {
        return None;
    };
    if aggregates.is_empty() || !grouping_functions.is_empty() || grouping_sets.len() > 1 || op.children.len() != 1 {
        return None;
    }
    if grouping_sets.len() == 1 && grouping_sets[0].len() != groups.len() {
        return None;
    }
    let kinds: Vec<Frequency> = aggregates.iter().map(frequency_kind).collect::<Option<_>>()?;
    // one set: the same value, filter and DISTINCT
    let first = &aggregates[0];
    let value = first.children[0].clone();
    if aggregates.iter().any(|a| {
        !equals(&a.children[0], &value)
            || a.distinct != first.distinct
            || match (&a.filter, &first.filter) {
                (None, None) => false,
                (Some(a), Some(b)) => !equals(a, b),
                _ => true,
            }
    }) {
        return None;
    }
    let group_count = groups.len();
    // stage 1: the groups and the value (and the filter), with how many rows and the smallest sort key of the order
    let mut frequency_groups: Vec<BoundExpr> = groups.clone();
    frequency_groups.push(value.clone());
    let filter_column = first.filter.as_ref().map(|filter| {
        frequency_groups.push(filter.clone());
        frequency_groups.len() - 1
    });
    let mut frequency_aggregates: Vec<BoundAggregate> = Vec::new();
    let count_column = if first.distinct {
        None
    } else {
        let count_star = BuiltinFunctions::get().aggregate("count_star")?;
        frequency_aggregates.push(bind_aggregate_function(count_star, Vec::new(), None, false).ok()?);
        Some(0)
    };
    let stage1_groups = *next;
    let stage1_aggregates = *next + 1;
    let stage2_groups = *next + 2;
    let stage2_aggregates = *next + 3;
    let projection_index = *next + 4;
    // the order of each mode that keeps it: the smallest sort key of the order among a value's rows
    let mut order_keys: Vec<Option<BoundExpr>> = Vec::with_capacity(aggregates.len());
    for (aggregate, kind) in aggregates.iter().zip(&kinds) {
        if *kind != Frequency::Mode || aggregate.order_by.is_empty() {
            order_keys.push(None);
            continue;
        }
        let key = ordered_sort_key(&aggregate.order_by)?;
        let min = bind_aggregate("min", key)?;
        let at = match frequency_aggregates.iter().position(|a| same_aggregate(a, &min)) {
            Some(at) => at,
            None => {
                frequency_aggregates.push(min);
                frequency_aggregates.len() - 1
            }
        };
        let ty = frequency_aggregates[at].return_type.clone();
        order_keys.push(Some(BoundExpr::column_ref(
            ColumnBinding::new(stage1_aggregates, at),
            ty,
            "",
        )));
    }
    // stage 2: the groups, with the finalize of each aggregate over the values and their frequencies
    let value_ref = BoundExpr::column_ref(
        ColumnBinding::new(stage1_groups, group_count),
        value.return_type.clone(),
        "",
    );
    let frequency = match count_column {
        Some(at) => BoundExpr::column_ref(ColumnBinding::new(stage1_aggregates, at), LogicalType::BIGINT, ""),
        None => BoundExpr::constant(Value::bigint(1)),
    };
    // all three skip NULLs
    let not_null = BoundExpr::new(
        BoundExprKind::Operator {
            op: BoundOperator::IsNotNull,
            children: vec![value_ref.clone()],
        },
        LogicalType::BOOLEAN,
    );
    let filter = match filter_column {
        Some(at) => BoundExpr::new(
            BoundExprKind::Conjunction {
                and: true,
                children: vec![
                    BoundExpr::column_ref(ColumnBinding::new(stage1_groups, at), LogicalType::BOOLEAN, ""),
                    not_null,
                ],
            },
            LogicalType::BOOLEAN,
        ),
        None => not_null,
    };
    let mut final_aggregates: Vec<BoundAggregate> = Vec::new();
    let mut results = Vec::with_capacity(aggregates.len());
    for ((aggregate, kind), order_key) in aggregates.iter().zip(&kinds).zip(order_keys) {
        let mut add = |bound: BoundAggregate| -> BoundExpr {
            let at = match final_aggregates.iter().position(|a| same_aggregate(a, &bound)) {
                Some(at) => at,
                None => {
                    final_aggregates.push(bound);
                    final_aggregates.len() - 1
                }
            };
            BoundExpr::column_ref(
                ColumnBinding::new(stage2_aggregates, at),
                final_aggregates[at].return_type.clone(),
                "",
            )
        };
        let result = match kind {
            // `FinalizeHistogramRewrite`
            Frequency::Histogram => {
                let entry = crate::function::nested::bind_nested_function(
                    "row",
                    vec![String::new(), String::new()],
                    vec![
                        value_ref.clone(),
                        frequency.clone().cast_to(&LogicalType::UBIGINT, false),
                    ],
                )
                .ok()?;
                let list = bind_with_filter("list", vec![entry], &filter)?;
                let list = add(list);
                let sorted = bind_scalar("list_sort", vec![list])?;
                bind_scalar("map_from_entries", vec![sorted])?
            }
            // `FinalizeModeRewrite`: the most frequent value, the first of its order among equally frequent ones
            Frequency::Mode => match order_key {
                Some(order_key) => {
                    let key = crate::function::extras::bind_function(
                        "create_sort_key",
                        &[],
                        vec![
                            frequency.clone(),
                            BoundExpr::constant(Value::varchar("DESC NULLS LAST")),
                            order_key,
                            BoundExpr::constant(Value::varchar("ASC NULLS LAST")),
                        ],
                    )
                    .ok()?;
                    add(bind_with_filter("arg_min", vec![value_ref.clone(), key], &filter)?)
                }
                None => add(bind_with_filter(
                    "arg_max",
                    vec![value_ref.clone(), frequency.clone()],
                    &filter,
                )?),
            },
            // `FinalizeEntropyRewrite`: log2(n) - sum(f * log2(f)) / n, 0 without rows
            Frequency::Entropy => {
                let total = add(bind_with_filter("sum", vec![frequency.clone()], &filter)?);
                let log_frequency = bind_scalar("log2", vec![frequency.clone()])?;
                let weighted = bind_scalar("*", vec![frequency.clone(), log_frequency])?;
                let weighted = add(bind_with_filter("sum", vec![weighted], &filter)?);
                let log_total = bind_scalar("log2", vec![total.clone()])?;
                let normalized = bind_scalar("/", vec![weighted, total])?;
                let entropy = bind_scalar("-", vec![log_total, normalized])?;
                BoundExpr::new(
                    BoundExprKind::Operator {
                        op: BoundOperator::Coalesce,
                        children: vec![entropy, BoundExpr::constant(Value::double(0.0))],
                    },
                    LogicalType::DOUBLE,
                )
            }
        };
        if result.return_type != aggregate.return_type {
            return None;
        }
        results.push(result);
    }
    // the operators: stage 1 over the input, stage 2 over stage 1, the projection over stage 2
    let original_groups = groups.clone();
    let (old_groups, old_aggregates) = (*group_index, *aggregate_index);
    let aggregate_count = aggregates.len();
    let input = op.children.pop()?;
    let stage1 = LogicalOperator::new(
        K::Aggregate {
            group_index: stage1_groups,
            aggregate_index: stage1_aggregates,
            groupings_index: *next + 5,
            groups: frequency_groups,
            aggregates: frequency_aggregates,
            grouping_sets: Vec::new(),
            grouping_functions: Vec::new(),
            perfect_hash: None,
            domain_cap: None,
        },
        vec![input],
    );
    let stage2_group_refs: Vec<BoundExpr> = original_groups
        .iter()
        .enumerate()
        .map(|(at, g)| BoundExpr::column_ref(ColumnBinding::new(stage1_groups, at), g.return_type.clone(), ""))
        .collect();
    let stage2 = LogicalOperator::new(
        K::Aggregate {
            group_index: stage2_groups,
            aggregate_index: stage2_aggregates,
            groupings_index: *next + 6,
            groups: stage2_group_refs,
            aggregates: final_aggregates,
            grouping_sets: Vec::new(),
            grouping_functions: Vec::new(),
            perfect_hash: None,
            domain_cap: None,
        },
        vec![stage1],
    );
    *next += 7;
    let mut map = HashMap::new();
    let mut expressions = Vec::with_capacity(group_count + aggregate_count);
    for (at, group) in original_groups.iter().enumerate() {
        map.insert(
            ColumnBinding::new(old_groups, at),
            ColumnBinding::new(projection_index, at),
        );
        expressions.push(BoundExpr::column_ref(
            ColumnBinding::new(stage2_groups, at),
            group.return_type.clone(),
            "",
        ));
    }
    for (at, result) in results.into_iter().enumerate() {
        map.insert(
            ColumnBinding::new(old_aggregates, at),
            ColumnBinding::new(projection_index, group_count + at),
        );
        expressions.push(result);
    }
    *op = LogicalOperator::new(
        K::Projection {
            table_index: projection_index,
            expressions,
        },
        vec![stage2],
    );
    Some(map)
}

/// `create_sort_key` of an aggregate's ORDER BY.
fn ordered_sort_key(order_by: &[(BoundExpr, pintail_common::sort_key::OrderModifiers)]) -> Option<BoundExpr> {
    let mut keys = Vec::with_capacity(order_by.len() * 2);
    for (expr, modifiers) in order_by {
        let order = match modifiers.order {
            OrderType::Ascending => "ASC",
            OrderType::Descending => "DESC",
        };
        let nulls = match modifiers.nulls {
            NullOrder::NullsFirst => "NULLS FIRST",
            NullOrder::NullsLast => "NULLS LAST",
        };
        keys.push(expr.clone());
        keys.push(BoundExpr::constant(Value::varchar(format!("{order} {nulls}"))));
    }
    crate::function::extras::bind_function("create_sort_key", &[], keys).ok()
}

/// An aggregate of the rows `filter` keeps, its arguments apart.
fn bind_with_filter(name: &str, children: Vec<BoundExpr>, filter: &BoundExpr) -> Option<BoundAggregate> {
    let set = BuiltinFunctions::get().aggregate(name)?;
    crate::function::binder::bind_aggregate_function_unpacked(set, children, Some(filter.clone()), false).ok()
}

/// Whether two aggregates compute the same (`FindExpression`).
fn same_aggregate(a: &BoundAggregate, b: &BoundAggregate) -> bool {
    a.function.name == b.function.name
        && a.distinct == b.distinct
        && a.return_type == b.return_type
        && a.children.len() == b.children.len()
        && a.children.iter().zip(&b.children).all(|(x, y)| equals(x, y))
        && match (&a.filter, &b.filter) {
            (None, None) => true,
            (Some(x), Some(y)) => equals(x, y),
            _ => false,
        }
}

/// `RewriteAggregateCallbacks`: each aggregate replaced by its function's direct rewrite, where it has one.
fn rewrite_aggregate_callbacks(op: &mut LogicalOperator) {
    for child in &mut op.children {
        rewrite_aggregate_callbacks(child);
    }
    if let K::Aggregate {
        aggregates,
        groups,
        grouping_sets,
        ..
    } = &mut op.kind
    {
        for aggregate in aggregates.iter_mut() {
            // `OrderedAggregateOptimizer`: the ORDER BY without what does not change it, then the direct rewrite
            if aggregate.function.export.is_some() {
                continue;
            }
            simplify_order(&mut aggregate.order_by, groups, grouping_sets);
            if let Some(rewritten) = rewrite_ordered_first(aggregate) {
                *aggregate = rewritten;
            }
        }
    }
}

/// `BoundOrderModifier::Simplify`: a key that came before, in any direction, orders nothing more, nor does a group
/// of the aggregate (one value per group) unless a grouping set leaves it out.
fn simplify_order(
    order_by: &mut Vec<(BoundExpr, pintail_common::sort_key::OrderModifiers)>,
    groups: &[BoundExpr],
    grouping_sets: &[std::collections::BTreeSet<usize>],
) {
    let mut seen: Vec<BoundExpr> = Vec::new();
    order_by.retain(|(expr, _)| {
        if seen.iter().any(|e| equals(e, expr)) {
            return false;
        }
        seen.push(expr.clone());
        match groups.iter().position(|g| equals(g, expr)) {
            Some(at) => grouping_sets.iter().any(|set| !set.contains(&at)),
            None => true,
        }
    });
}

/// `RewriteOrderedFirst`: `first`, `last` or `any_value` with an ORDER BY is the argument at the smallest (largest)
/// sort key of the order, which `arg_min_null`, `arg_max_null` or (skipping NULLs) `arg_min` find without sorting.
/// A state that is exported is not rewritten (`TryDirectAggregateRewrite`).
fn rewrite_ordered_first(aggregate: &BoundAggregate) -> Option<BoundAggregate> {
    if aggregate.order_by.is_empty() || aggregate.function.export.is_some() || aggregate.distinct {
        return None;
    }
    let name = match aggregate.function.name.as_str() {
        "first" | "arbitrary" => "arg_min_null",
        "last" => "arg_max_null",
        "any_value" => "arg_min",
        _ => return None,
    };
    let mut keys = Vec::with_capacity(aggregate.order_by.len() * 2);
    for (expr, modifiers) in &aggregate.order_by {
        let order = match modifiers.order {
            OrderType::Ascending => "ASC",
            OrderType::Descending => "DESC",
        };
        let nulls = match modifiers.nulls {
            NullOrder::NullsFirst => "NULLS FIRST",
            NullOrder::NullsLast => "NULLS LAST",
        };
        keys.push(expr.clone());
        keys.push(BoundExpr::constant(Value::varchar(format!("{order} {nulls}"))));
    }
    let key = crate::function::extras::bind_function("create_sort_key", &[], keys).ok()?;
    let mut children = aggregate.children.clone();
    children.push(key);
    let set = BuiltinFunctions::get().aggregate(name)?;
    let rewritten =
        crate::function::binder::bind_aggregate_function_unpacked(set, children, aggregate.filter.clone(), false)
            .ok()?;
    (rewritten.return_type == aggregate.return_type).then_some(rewritten)
}

fn bind_aggregate(name: &str, child: BoundExpr) -> Option<BoundAggregate> {
    let set = BuiltinFunctions::get().aggregate(name)?;
    bind_aggregate_function(set, vec![child], None, false).ok()
}

fn bind_scalar(name: &str, children: Vec<BoundExpr>) -> Option<BoundExpr> {
    if crate::function::generic::is_generic_function(name) {
        return crate::function::generic::bind_generic_function(name, children).ok();
    }
    let set = BuiltinFunctions::get().scalar(name)?;
    let operator = matches!(name, "+" | "-" | "*" | "/");
    bind_scalar_function(set, children, operator, &try_evaluate_scalar).ok()
}

fn equals(a: &BoundExpr, b: &BoundExpr) -> bool {
    let unnamed = |expression: &BoundExpr| {
        let mut expression = expression.clone();
        expression.walk_mut(&mut |e| e.alias.clear());
        expression.to_string()
    };
    a.return_type == b.return_type && unnamed(a) == unnamed(b)
}

pub(super) fn aggregate_equals(a: &BoundAggregate, b: &BoundAggregate) -> bool {
    a.function.name == b.function.name
        && a.return_type == b.return_type
        && a.distinct == b.distinct
        && a.children.len() == b.children.len()
        && a.children.iter().zip(&b.children).all(|(x, y)| equals(x, y))
        && a.filter.is_none() == b.filter.is_none()
        && a.filter.iter().zip(&b.filter).all(|(x, y)| equals(x, y))
        && a.order_by.len() == b.order_by.len()
        && a.order_by
            .iter()
            .zip(&b.order_by)
            .all(|((x, m), (y, n))| m == n && equals(x, y))
}

/// `FilterRejectsNull`: whether rows `filter` keeps have `expr` not NULL.
fn filter_rejects_null(filter: &BoundExpr, expr: &BoundExpr) -> bool {
    match &filter.kind {
        BoundExprKind::Conjunction { and: true, children } => children.iter().any(|c| filter_rejects_null(c, expr)),
        BoundExprKind::Conjunction { and: false, children } => {
            !children.is_empty() && children.iter().all(|c| filter_rejects_null(c, expr))
        }
        BoundExprKind::Operator {
            op: BoundOperator::IsNotNull,
            children,
        } => children.first().is_some_and(|c| equals(c, expr)),
        BoundExprKind::Comparison { op, left, right } => {
            !matches!(op, ComparisonOp::DistinctFrom | ComparisonOp::NotDistinctFrom)
                && (equals(left, expr) || equals(right, expr))
        }
        _ => false,
    }
}

fn column_binding(expr: &BoundExpr) -> Option<ColumnBinding> {
    match &expr.kind {
        BoundExprKind::ColumnRef { binding, depth: 0 } => Some(*binding),
        _ => None,
    }
}

/// `NotNullExpressionAnalyzer::IsNotNull`: whether `expr` over the rows of `op` is never NULL.
pub(super) fn is_not_null(op: &LogicalOperator, expr: &BoundExpr, root: &LogicalOperator) -> bool {
    match &op.kind {
        K::Projection {
            table_index,
            expressions,
        } => {
            let Some(binding) = column_binding(expr) else {
                return false;
            };
            binding.table_index == *table_index
                && expressions
                    .get(binding.column_index)
                    .is_some_and(|source| op.children.len() == 1 && is_not_null(&op.children[0], source, root))
        }
        K::Filter { expressions } => {
            expressions.iter().any(|filter| filter_rejects_null(filter, expr))
                || (op.children.len() == 1 && is_not_null(&op.children[0], expr, root))
        }
        K::Join { join_type, .. } => {
            let Some(binding) = column_binding(expr) else {
                return false;
            };
            if !op.column_bindings().contains(&binding) {
                return false;
            }
            let sides: Vec<usize> = (0..op.children.len())
                .filter(|&i| op.children[i].column_bindings().contains(&binding))
                .collect();
            let [side] = sides.as_slice() else {
                return false;
            };
            let preserves = match join_type {
                JoinType::Inner => *side < 2,
                JoinType::Left | JoinType::Semi | JoinType::Anti | JoinType::Mark | JoinType::Single => *side == 0,
                JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => *side == 1,
                JoinType::Outer => false,
            };
            preserves && is_not_null(&op.children[*side], expr, root)
        }
        // a MARK join is a `LogicalComparisonJoin` in C++: it keeps each row of its left side once
        K::MarkJoin { .. } => {
            let Some(binding) = column_binding(expr) else {
                return false;
            };
            op.children.len() == 2
                && op.children[0].column_bindings().contains(&binding)
                && is_not_null(&op.children[0], expr, root)
        }
        K::Get {
            table,
            table_index,
            column_ids,
            ..
        } => {
            let Some(binding) = column_binding(expr) else {
                return false;
            };
            if binding.table_index != *table_index {
                return false;
            }
            let Some(&column) = column_ids.get(binding.column_index) else {
                return false;
            };
            if column == COLUMN_IDENTIFIER_ROW_ID {
                return false;
            }
            // unknown statistics are no proof
            super::statistics::table_statistics(table)
                .and_then(|all| all.get(column).cloned())
                .is_some_and(|stats| stats.can_be_valid && !stats.can_be_null)
        }
        K::CteRef {
            table_index, cte_index, ..
        } => {
            let Some(binding) = column_binding(expr) else {
                return false;
            };
            if binding.table_index != *table_index {
                return false;
            }
            let Some(definition) = find_cte(root, *cte_index) else {
                return false;
            };
            let Some(source) = definition.column_bindings().get(binding.column_index).copied() else {
                return false;
            };
            is_not_null(
                definition,
                &BoundExpr::column_ref(source, expr.return_type.clone(), ""),
                root,
            )
        }
        _ => false,
    }
}

fn find_cte(op: &LogicalOperator, cte: usize) -> Option<&LogicalOperator> {
    if let K::MaterializedCte { table_index, .. } = op.kind
        && table_index == cte
    {
        return op.children.first();
    }
    op.children.iter().find_map(|child| find_cte(child, cte))
}
