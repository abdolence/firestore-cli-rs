use super::{Argument, CODEGEN_DOCUMENTS_PATH};
use crate::errors::{FsqError, FsqResult, UnshownConstruct};
use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
use firestore::gcloud_sdk::google::firestore::v1::{ArrayValue, Value};
use firestore::{
    FirestoreAggregateSelection, FirestoreAggregateStage, FirestoreCollectionGroupSource,
    FirestoreCollectionSource, FirestoreDb, FirestoreDistinctStage, FirestoreExpr,
    FirestoreFieldsStage, FirestoreFunction, FirestoreGeoSearch, FirestoreIndexHint,
    FirestoreLimitStage, FirestoreOffsetStage, FirestorePipeline, FirestorePipelineOrdering,
    FirestorePipelineSource, FirestorePipelineStage, FirestoreQueryDirection, FirestoreSampleSize,
    FirestoreSampleStage, FirestoreSearch, FirestoreSearchQuery, FirestoreSelection,
    FirestoreSortStage, FirestoreTextSearch, FirestoreValue, FirestoreWhereStage,
};
use std::collections::BTreeMap;

// Writes the fluent builder calls that build a pipeline model.
//
// Every model enum is matched in full, so a new source, stage or expression does not compile
// until it has an arm. Functions are named by a string, and one without a method of its own is
// written as `raw`, which builds the same node.
pub(super) struct Emitter<'a> {
    arguments: &'a [Argument],
}

// The closure an expression is written in. A filter's `q` starts values from other builders
// than `e`, since its own methods build `Option` conditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closure {
    Expr,
    Filter,
}

// What the code of an expression builds, which decides how it is converted where a call needs
// another kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustKind {
    // A Rust value, such as `30` or an argument, that converts into a constant.
    Literal,
    Value,
    Condition,
}

struct RustExpr {
    code: String,
    kind: RustKind,
    closure: Closure,
}

// A call of a function as a method of its first argument, such as `a.add(b)`.
struct MethodCall<'f> {
    method: &'f str,
    kind: RustKind,
    receiver: &'f FirestoreExpr,
    arguments: &'f [FirestoreExpr],
}

impl Closure {
    // What starts a builder function, such as `and` or `conditional`.
    fn values(self) -> &'static str {
        match self {
            Self::Expr => "e",
            Self::Filter => "q.values()",
        }
    }

    fn field(self, path: &str) -> String {
        match self {
            Self::Expr => format!("e.field({path:?})"),
            Self::Filter => format!("FirestoreExpr::field({path:?})"),
        }
    }

    fn constant(self, literal: &str) -> String {
        match self {
            Self::Expr => format!("e.constant({literal})"),
            Self::Filter => format!("q.constant({literal})"),
        }
    }
}

impl RustExpr {
    // As `impl Into<FirestoreExpr>`, which most arguments take.
    fn into_argument(self) -> String {
        self.code
    }

    // As a `FirestoreExpr`, which a receiver and an item of a list need.
    fn into_expr(self) -> String {
        match self.kind {
            RustKind::Literal => self.closure.constant(&self.code),
            RustKind::Value => self.code,
            RustKind::Condition => format!("FirestoreExpr::from({})", self.code),
        }
    }

    // As a `FirestoreBoolExpr`.
    fn into_condition(self) -> String {
        match self.kind {
            RustKind::Condition => self.code,
            _ => format!("FirestoreBoolExpr::unchecked({})", self.into_expr()),
        }
    }
}

impl<'f> MethodCall<'f> {
    // `function` as a method of its first argument, when `FirestoreExpr` has one that builds
    // exactly this call. `equal(x, null)` is `is_null`'s definition.
    fn of(function: &'f FirestoreFunction) -> Option<Self> {
        let (receiver, arguments) = function.args.split_first()?;
        let (method, kind, arguments) = match (function.name.as_str(), arguments) {
            ("equal", [FirestoreExpr::Constant(constant)])
                if matches!(constant.value.value_type, Some(ValueType::NullValue(_))) =>
            {
                ("is_null", RustKind::Condition, &[][..])
            }
            (name, arguments) => {
                let (method, kind) = receiver_method(name, function.args.len())?;
                (method, kind, arguments)
            }
        };
        Some(Self {
            method,
            kind,
            receiver,
            arguments,
        })
    }
}

impl<'a> Emitter<'a> {
    pub(super) fn new(arguments: &'a [Argument]) -> Self {
        Self { arguments }
    }

    pub(super) fn pipeline(&self, start: &str, pipeline: &FirestorePipeline) -> FsqResult<String> {
        let FirestorePipeline { source, stages } = pipeline;
        let mut code = format!("{start}{}", Self::source(source)?);
        for stage in stages {
            code.push_str(&self.stage(stage)?);
        }
        Ok(code)
    }

    fn source(source: &FirestorePipelineSource) -> FsqResult<String> {
        let untranslated = match source {
            FirestorePipelineSource::Collection(collection) => return Self::collection(collection),
            FirestorePipelineSource::CollectionGroup(group) => {
                return Self::collection_group(group)
            }
            // Codegen shows the sources of a plain `FROM` and leaves these out. A `SELECT` reads
            // a subcollection only in a join or a subquery, and only an `INSERT` reads literals.
            FirestorePipelineSource::Database => UnshownConstruct::DatabaseSource,
            FirestorePipelineSource::Documents(_) => UnshownConstruct::DocumentsSource,
            FirestorePipelineSource::Subcollection(_) | FirestorePipelineSource::Literals(_) => {
                UnshownConstruct::NotFromASelect
            }
        };
        Err(FsqError::CodegenNotShown(untranslated))
    }

    fn collection(source: &FirestoreCollectionSource) -> FsqResult<String> {
        let FirestoreCollectionSource {
            collection_id,
            parent,
            force_index,
            search,
        } = source;
        Self::refuse_index_hint(force_index)?;
        let parent = match parent {
            Some(parent) => Self::parent(parent),
            None => String::new(),
        };
        let search = Self::search(search.as_ref())?;
        Ok(format!(".from({collection_id:?}){parent}{search}"))
    }

    fn collection_group(source: &FirestoreCollectionGroupSource) -> FsqResult<String> {
        let FirestoreCollectionGroupSource {
            collection_id,
            force_index,
            search,
        } = source;
        Self::refuse_index_hint(force_index)?;
        let search = Self::search(search.as_ref())?;
        Ok(format!(
            ".from({collection_id:?}).all_descendants(){search}"
        ))
    }

    fn refuse_index_hint(hint: &Option<FirestoreIndexHint>) -> FsqResult<()> {
        match hint {
            Some(_) => Err(FsqError::CodegenNotShown(UnshownConstruct::NotFromASelect)),
            None => Ok(()),
        }
    }

    // `.search(..)` of a source's search, which Firestore accepts only right after the source.
    fn search(search: Option<&FirestoreSearch>) -> FsqResult<String> {
        let Some(FirestoreSearch {
            query,
            limit,
            offset,
            retrieval_depth,
            language_code,
        }) = search
        else {
            return Ok(String::new());
        };
        // No SQL text sets these, so the snippet has no call for them.
        if limit.is_some()
            || offset.is_some()
            || retrieval_depth.is_some()
            || language_code.is_some()
        {
            return Err(FsqError::CodegenNotShown(UnshownConstruct::NotFromASelect));
        }
        let code = match query {
            FirestoreSearchQuery::Text(FirestoreTextSearch {
                query,
                sort_by_score,
                score_field,
            }) => {
                // The query's text, which `s.text` takes as a string, is what the service receives.
                let mut code = format!("s.text(|_| {:?})", query.to_string());
                if *sort_by_score {
                    code.push_str(".sort_by_score()");
                }
                if let Some(field) = score_field {
                    code.push_str(&format!(".score_field({field:?})"));
                }
                code
            }
            FirestoreSearchQuery::Geo(FirestoreGeoSearch {
                field,
                center,
                max_distance_meters,
                sort_by_distance,
            }) => {
                let mut code = format!(
                    "s.geo_within({field:?}, FirestoreLatLng(FirestoreGeoPoint {{ latitude: {}, longitude: {} }}), {})",
                    Self::double(center.0.latitude),
                    Self::double(center.0.longitude),
                    Self::double(*max_distance_meters),
                );
                if *sort_by_distance {
                    code.push_str(".sort_by_distance()");
                }
                code
            }
        };
        Ok(format!(".search(|s| {code})"))
    }

    // `.parent(..)` of the document `parent`, built from the snippet's own `db`. The translator
    // wrote `parent` below the codegen documents path, as a document path.
    fn parent(parent: &str) -> String {
        let relative = FirestoreDb::relative_document_name(CODEGEN_DOCUMENTS_PATH, parent);
        let segments: Vec<&str> = relative.split('/').collect();
        let documents: Vec<String> = segments
            .iter()
            .step_by(2)
            .zip(segments.iter().skip(1).step_by(2))
            .map(|(collection_id, document_id)| format!("({collection_id:?}, {document_id:?})?"))
            .collect();
        format!(".parent(db.parent_path{})", documents.join(".at"))
    }

    fn stage(&self, stage: &FirestorePipelineStage) -> FsqResult<String> {
        let untranslated = match stage {
            FirestorePipelineStage::Where(FirestoreWhereStage { condition }) => {
                let condition = FirestoreExpr::from(condition.clone());
                return Ok(format!(".filter(|q| {})", self.filter(&condition)?));
            }
            FirestorePipelineStage::Fields(FirestoreFieldsStage { fields }) => {
                return Ok(format!(".fields(|e| [{}])", self.selections(fields)?))
            }
            FirestorePipelineStage::Sort(FirestoreSortStage { orderings }) => {
                return Ok(format!(".sort(|e| [{}])", self.orderings(orderings)?))
            }
            FirestorePipelineStage::Limit(FirestoreLimitStage { limit }) => {
                return Ok(format!(".limit({limit})"))
            }
            FirestorePipelineStage::Offset(FirestoreOffsetStage { offset }) => {
                return Ok(format!(".offset({offset})"))
            }
            FirestorePipelineStage::Sample(FirestoreSampleStage { size }) => match size {
                FirestoreSampleSize::Fraction(fraction) => {
                    return Ok(format!(
                        ".sample(FirestoreSampleSize::Fraction({}))",
                        Self::double(*fraction)
                    ))
                }
                // Only `TABLESAMPLE BERNOULLI` builds a sample, and it keeps a fraction.
                FirestoreSampleSize::Documents(_) => UnshownConstruct::NotFromASelect,
            },
            FirestorePipelineStage::Aggregate(FirestoreAggregateStage {
                accumulators,
                groups,
            }) => return self.aggregate(accumulators, groups),
            FirestorePipelineStage::Distinct(FirestoreDistinctStage { groups }) => {
                return Ok(format!(".distinct(|e| [{}])", self.selections(groups)?))
            }
            // Codegen shows the stages of a plain `SELECT` and leaves these out. A `SELECT *`
            // with more columns gets an add_fields stage, and a correlated subquery gets
            // define_variables, as a join does.
            FirestorePipelineStage::AddFields(_) => UnshownConstruct::ColumnBesideStar,
            FirestorePipelineStage::RemoveFields(_) => UnshownConstruct::ExceptColumns,
            FirestorePipelineStage::Union(_) => UnshownConstruct::Union,
            FirestorePipelineStage::Unnest(_) => UnshownConstruct::Unnest,
            FirestorePipelineStage::DefineVariables(_) => UnshownConstruct::Join,
            // No `SELECT` translates to these, which only the fluent API or a write builds.
            FirestorePipelineStage::Raw(_)
            | FirestorePipelineStage::FindNearest(_)
            | FirestorePipelineStage::ReplaceWith(_) => UnshownConstruct::NotFromASelect,
        };
        Err(FsqError::CodegenNotShown(untranslated))
    }

    fn aggregate(
        &self,
        accumulators: &[FirestoreAggregateSelection],
        groups: &[FirestoreSelection],
    ) -> FsqResult<String> {
        let accumulators = joined(
            accumulators
                .iter()
                .map(|selection| self.accumulator(selection)),
        )?;
        Ok(match groups.is_empty() {
            true => format!(".aggregate(|e| [{accumulators}])"),
            false => format!(
                ".aggregate_grouped(|e| [{}], |e| [{accumulators}])",
                self.selections(groups)?
            ),
        })
    }

    // An accumulator under its alias. Each has a method of `FirestoreExpr` with its wire name,
    // except a `count` of no argument.
    fn accumulator(
        &self,
        FirestoreAggregateSelection { aggregate, alias }: &FirestoreAggregateSelection,
    ) -> FsqResult<String> {
        let FirestoreFunction { name, args } = &FirestoreFunction::from(aggregate.clone());
        let closure = Closure::Expr;
        let call = match (name.as_str(), args.as_slice()) {
            ("count", []) => "e.count_all()".to_string(),
            ("count_if", [condition]) => format!(
                "{}.count_if()",
                self.expr(condition, closure)?.into_condition()
            ),
            (
                "count" | "count_distinct" | "sum" | "average" | "minimum" | "maximum" | "first"
                | "last" | "array_agg" | "array_agg_distinct",
                [argument],
            ) => format!("{}.{name}()", self.expr(argument, closure)?.into_expr()),
            _ => format!(
                "FirestoreAggregate::raw({name:?}, [{}])",
                self.list(args, closure, RustExpr::into_expr)?
            ),
        };
        Ok(format!("{call}.alias({alias:?})"))
    }

    // `condition` in the filter builder's own terms, as the `filter` closure returns it: an
    // `Option<FirestoreBoolExpr>`.
    fn filter(&self, condition: &FirestoreExpr) -> FsqResult<String> {
        let FirestoreExpr::Function(function) = condition else {
            return Ok(format!(
                "q.condition({})",
                self.expr(condition, Closure::Filter)?.into_condition()
            ));
        };
        let connective = match function.name.as_str() {
            "and" => Some("for_all"),
            "or" => Some("for_any"),
            _ => None,
        };
        if let Some(connective) = connective {
            let conditions = joined(function.args.iter().map(|operand| self.filter(operand)))?;
            return Ok(format!("q.{connective}([{conditions}])"));
        }
        Ok(match MethodCall::of(function) {
            Some(MethodCall {
                method,
                kind: RustKind::Condition,
                receiver,
                arguments,
            }) => {
                let compared = match receiver {
                    FirestoreExpr::Field(path) => format!("q.field({path:?})"),
                    other => format!("q.expr({})", self.expr(other, Closure::Filter)?.into_expr()),
                };
                let arguments = self.list(arguments, Closure::Filter, RustExpr::into_argument)?;
                format!("{compared}.{method}({arguments})")
            }
            _ => format!(
                "q.condition({})",
                self.function(function, Closure::Filter)?.into_condition()
            ),
        })
    }

    fn selections(&self, selections: &[FirestoreSelection]) -> FsqResult<String> {
        // Beside an aliased item, which is a selection already, a plain expression must become
        // one too, so that the list has one type.
        let mixed = selections.iter().any(|selection| selection.alias.is_some())
            && selections.iter().any(|selection| selection.alias.is_none());
        joined(selections.iter().map(|FirestoreSelection { expr, alias }| {
            let expr = self.expr(expr, Closure::Expr)?;
            Ok(match alias {
                Some(alias) => {
                    let aliased = match expr.kind {
                        RustKind::Condition => expr.code,
                        _ => expr.into_expr(),
                    };
                    format!("{aliased}.alias({alias:?})")
                }
                None if mixed => format!("FirestoreSelection::from({})", expr.into_expr()),
                None => expr.into_expr(),
            })
        }))
    }

    fn orderings(&self, orderings: &[FirestorePipelineOrdering]) -> FsqResult<String> {
        joined(
            orderings
                .iter()
                .map(|FirestorePipelineOrdering { expr, direction }| {
                    let method = match direction {
                        FirestoreQueryDirection::Ascending => "asc",
                        FirestoreQueryDirection::Descending => "desc",
                    };
                    Ok(format!(
                        "{}.{method}()",
                        self.expr(expr, Closure::Expr)?.into_expr()
                    ))
                }),
        )
    }

    fn expr(&self, expr: &FirestoreExpr, closure: Closure) -> FsqResult<RustExpr> {
        let (code, kind) = match expr {
            FirestoreExpr::Field(path) => (closure.field(path), RustKind::Value),
            FirestoreExpr::Constant(constant) => (Self::literal(constant)?, RustKind::Literal),
            FirestoreExpr::Variable(name) => {
                match self
                    .arguments
                    .iter()
                    .find(|argument| &argument.placeholder == name)
                {
                    Some(argument) => (argument.identifier.clone(), RustKind::Literal),
                    None => return Err(FsqError::CodegenNotShown(UnshownConstruct::Join)),
                }
            }
            FirestoreExpr::Function(function) => return self.function(function, closure),
            FirestoreExpr::ArraySubquery(_) | FirestoreExpr::ScalarSubquery(_) => {
                return Err(FsqError::CodegenNotShown(UnshownConstruct::Subquery))
            }
        };
        Ok(RustExpr {
            code,
            kind,
            closure,
        })
    }

    fn function(&self, function: &FirestoreFunction, closure: Closure) -> FsqResult<RustExpr> {
        let values = closure.values();
        let FirestoreFunction { name, args } = function;
        let name = name.as_str();
        let (code, kind) = match (name, args.as_slice()) {
            ("and" | "or", _) => (
                format!(
                    "{values}.{name}([{}])",
                    self.list(args, closure, RustExpr::into_condition)?
                ),
                RustKind::Condition,
            ),
            ("not", [operand]) => (
                format!(
                    "{values}.not({})",
                    self.expr(operand, closure)?.into_condition()
                ),
                RustKind::Condition,
            ),
            ("conditional", [test, if_true, if_false]) => (
                format!(
                    "{values}.conditional({}, {}, {})",
                    self.expr(test, closure)?.into_condition(),
                    self.expr(if_true, closure)?.into_argument(),
                    self.expr(if_false, closure)?.into_argument()
                ),
                RustKind::Value,
            ),
            ("coalesce" | "array", _) => (
                format!(
                    "{values}.{name}([{}])",
                    self.list(args, closure, RustExpr::into_expr)?
                ),
                RustKind::Value,
            ),
            ("switch_on", [_, _, ..]) => {
                let (cases, default) = args.split_at(args.len() / 2 * 2);
                let cases = self.pairs(cases, closure, RustExpr::into_condition)?;
                let code = match default.first() {
                    Some(default) => format!(
                        "{values}.switch_on_with_default([{cases}], {})",
                        self.expr(default, closure)?.into_argument()
                    ),
                    None => format!("{values}.switch_on([{cases}])"),
                };
                (code, RustKind::Value)
            }
            ("concat", [receiver, others @ ..]) if !others.is_empty() => (
                format!(
                    "{}.concat([{}])",
                    self.expr(receiver, closure)?.into_expr(),
                    self.list(others, closure, RustExpr::into_expr)?
                ),
                RustKind::Value,
            ),
            _ => match MethodCall::of(function) {
                Some(MethodCall {
                    method,
                    kind,
                    receiver,
                    arguments,
                }) => (
                    format!(
                        "{}.{method}({})",
                        self.expr(receiver, closure)?.into_expr(),
                        self.list(arguments, closure, RustExpr::into_argument)?
                    ),
                    kind,
                ),
                None => {
                    // An empty array literal does not say its item type to `raw`.
                    let arguments = match args.is_empty() {
                        true => "Vec::<FirestoreExpr>::new()".to_string(),
                        false => format!("[{}]", self.list(args, closure, RustExpr::into_expr)?),
                    };
                    (
                        format!("{values}.raw({name:?}, {arguments})"),
                        RustKind::Value,
                    )
                }
            },
        };
        Ok(RustExpr {
            code,
            kind,
            closure,
        })
    }

    fn list(
        &self,
        exprs: &[FirestoreExpr],
        closure: Closure,
        written: fn(RustExpr) -> String,
    ) -> FsqResult<String> {
        joined(
            exprs
                .iter()
                .map(|expr| Ok(written(self.expr(expr, closure)?))),
        )
    }

    fn pairs(
        &self,
        exprs: &[FirestoreExpr],
        closure: Closure,
        key: fn(RustExpr) -> String,
    ) -> FsqResult<String> {
        let keys = exprs.iter().step_by(2);
        let values = exprs.iter().skip(1).step_by(2);
        joined(keys.zip(values).map(|(pair_key, pair_value)| {
            Ok(format!(
                "({}, {})",
                key(self.expr(pair_key, closure)?),
                self.expr(pair_value, closure)?.into_expr()
            ))
        }))
    }

    fn literal(constant: &FirestoreValue) -> FsqResult<String> {
        let no_literal = || FsqError::CodegenNotShown(UnshownConstruct::Constant(constant.clone()));
        Ok(match &constant.value.value_type {
            Some(ValueType::NullValue(_)) => "None::<bool>".to_string(),
            Some(ValueType::BooleanValue(value)) => value.to_string(),
            Some(ValueType::IntegerValue(value)) => Self::integer(*value),
            Some(ValueType::DoubleValue(value)) => Self::double(*value),
            Some(ValueType::StringValue(value)) => format!("{value:?}"),
            Some(ValueType::ReferenceValue(path)) => Self::reference(path),
            Some(value @ ValueType::ArrayValue(array)) => match Self::references(array) {
                Some(paths) if !paths.is_empty() => {
                    let references: Vec<String> = paths.into_iter().map(Self::reference).collect();
                    format!("[{}]", references.join(", "))
                }
                _ => format!(
                    "serde_json::json!({})",
                    Self::json(value).ok_or_else(no_literal)?
                ),
            },
            Some(value @ ValueType::MapValue(_)) => {
                format!(
                    "serde_json::json!({})",
                    Self::json(value).ok_or_else(no_literal)?
                )
            }
            _ => return Err(no_literal()),
        })
    }

    fn double(value: f64) -> String {
        match (
            value.is_nan(),
            value.is_infinite(),
            value.is_sign_positive(),
        ) {
            (true, _, _) => "f64::NAN".to_string(),
            (_, true, true) => "f64::INFINITY".to_string(),
            (_, true, false) => "f64::NEG_INFINITY".to_string(),
            _ => format!("{value:?}"),
        }
    }

    // An unsuffixed integer literal is an `i32`, which does not compile out of that range.
    fn integer(value: i64) -> String {
        match i32::try_from(value) {
            Ok(_) => value.to_string(),
            Err(_) => format!("{value}_i64"),
        }
    }

    // The reference `path`, in the database of the snippet's own `db` when the translator wrote it
    // in the codegen database.
    fn reference(path: &str) -> String {
        let relative = FirestoreDb::relative_document_name(CODEGEN_DOCUMENTS_PATH, path);
        // A path outside the codegen database comes back whole.
        match (relative != path).then_some(relative) {
            Some(relative) => {
                let template = format!("{{}}/{}", relative.replace('{', "{{").replace('}', "}}"));
                format!("FirestoreReference::new(format!({template:?}, db.get_documents_path()))")
            }
            None => format!("FirestoreReference::new({path:?}.to_string())"),
        }
    }

    // The paths of `array` when every element is a reference.
    fn references(array: &ArrayValue) -> Option<Vec<&str>> {
        array
            .values
            .iter()
            .map(|element| match &element.value_type {
                Some(ValueType::ReferenceValue(path)) => Some(path.as_str()),
                _ => None,
            })
            .collect()
    }

    // `value` in the syntax of `serde_json::json!`, which serialises to the same value. `None` for
    // a value JSON has no form for.
    fn json(value: &ValueType) -> Option<String> {
        let element = |value: &Value| Self::json(value.value_type.as_ref()?);
        Some(match value {
            ValueType::NullValue(_) => "null".to_string(),
            ValueType::BooleanValue(value) => value.to_string(),
            ValueType::IntegerValue(value) => Self::integer(*value),
            ValueType::DoubleValue(value) if value.is_finite() => format!("{value:?}"),
            ValueType::StringValue(value) => format!("{value:?}"),
            ValueType::ArrayValue(array) => format!(
                "[{}]",
                array
                    .values
                    .iter()
                    .map(element)
                    .collect::<Option<Vec<_>>>()?
                    .join(", ")
            ),
            ValueType::MapValue(map) => {
                // A map's fields have no order; sorted, the snippet is the same every time.
                let fields: BTreeMap<&String, _> = map.fields.iter().collect();
                let fields = fields
                    .into_iter()
                    .map(|(key, value)| Some(format!("{key:?}: {}", element(value)?)))
                    .collect::<Option<Vec<_>>>()?;
                format!("{{{}}}", fields.join(", "))
            }
            _ => return None,
        })
    }
}

// The `FirestoreExpr` method that calls the function `name` with its receiver and `arity - 1`
// more arguments, and the kind of its result. Only the functions that SQL syntax itself
// translates to have one, such as operators, `LIKE`, `SUBSTR` and `TRIM`; any other function is
// written as `raw`, which builds the same node.
fn receiver_method(name: &str, arity: usize) -> Option<(&str, RustKind)> {
    use RustKind::{Condition, Value};
    Some(match (name, arity) {
        ("mod", 2) => ("modulo", Value),
        ("substring", 3) => ("substring_with_length", Value),
        ("trim", 2) => ("trim_with", Value),
        ("ltrim", 2) => ("ltrim_with", Value),
        ("rtrim", 2) => ("rtrim_with", Value),
        ("exists" | "is_absent", 1) => (name, Condition),
        (
            "equal"
            | "not_equal"
            | "less_than"
            | "less_than_or_equal"
            | "greater_than"
            | "greater_than_or_equal"
            | "equal_any"
            | "not_equal_any"
            | "like",
            2,
        ) => (name, Condition),
        ("to_lower" | "to_upper" | "trim" | "ltrim" | "rtrim", 1) => (name, Value),
        (
            "add" | "subtract" | "multiply" | "divide" | "if_null" | "array_get" | "map_get"
            | "substring",
            2,
        ) => (name, Value),
        _ => return None,
    })
}

fn joined(items: impl Iterator<Item = FsqResult<String>>) -> FsqResult<String> {
    Ok(items.collect::<FsqResult<Vec<_>>>()?.join(", "))
}
