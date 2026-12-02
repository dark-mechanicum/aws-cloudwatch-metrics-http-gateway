//! Parsing of `PutMetricData` request payloads.
//!
//! A payload is parsed straight into the CloudWatch SDK types that are later uploaded, so every
//! metric is validated and converted exactly once and nothing is copied on the way to the buffer.
//!
//! The validation rules and the wording of the errors are part of the HTTP API: clients have
//! always seen exactly these messages, in exactly this order.

use std::fmt;

use aws_sdk_cloudwatch::primitives::{DateTime, DateTimeFormat};
use aws_sdk_cloudwatch::types::{Dimension, MetricDatum, StandardUnit, StatisticSet};
use serde_json::{Map, Value};
use tracing::warn;

const MIN_TEXT_LENGTH: usize = 1;
const MAX_TEXT_LENGTH: usize = 255;
const MAX_DIMENSIONS_PER_METRIC: usize = 30;

/// Units accepted in `MetricData[].Unit`, in the order validation errors list them.
const UNITS: [&str; 27] = [
    "Seconds",
    "Microseconds",
    "Milliseconds",
    "Bytes",
    "Kilobytes",
    "Megabytes",
    "Gigabytes",
    "Terabytes",
    "Bits",
    "Kilobits",
    "Megabits",
    "Gigabits",
    "Terabits",
    "Percent",
    "Count",
    "Bytes/Second",
    "Kilobytes/Second",
    "Megabytes/Second",
    "Gigabytes/Second",
    "Terabytes/Second",
    "Bits/Second",
    "Kilobits/Second",
    "Megabits/Second",
    "Gigabits/Second",
    "Terabits/Second",
    "Count/Second",
    "None",
];

/// One valid `PutMetricData` payload: the metrics of a single namespace.
#[derive(Debug)]
pub struct MetricsPayload {
    pub namespace: String,
    pub metric_data: Vec<MetricDatum>,
}

impl MetricsPayload {
    /// Parses a JSON payload, or returns every validation error found in it.
    ///
    /// `received_at` becomes the timestamp of the metrics that do not carry one.
    pub fn parse(json: Value, received_at: DateTime) -> Result<Self, Vec<String>> {
        let mut parser = Parser {
            received_at,
            errors: Vec::new(),
        };
        let root = Field::new(Some(json), Path::Root);
        match parser.required(root, Parser::payload) {
            Some(payload) if parser.errors.is_empty() => Ok(payload),
            _ => Err(parser.errors),
        }
    }
}

/// Walks a payload and collects every validation error instead of stopping at the first one.
///
/// Each rule returns `None` when its value cannot be used at all. A rule may also record an
/// error and still return a value, so a parsed result is valid only while `errors` is empty.
struct Parser {
    received_at: DateTime,
    errors: Vec<String>,
}

impl Parser {
    fn payload(&mut self, json: Value, path: Path) -> Option<MetricsPayload> {
        let mut object = self.object(json, path)?;
        let metric_data = self.required(object.take("MetricData"), Self::metric_data);
        let namespace = self.required(object.take("Namespace"), Self::namespace);
        Some(MetricsPayload {
            namespace: namespace?,
            metric_data: metric_data?,
        })
    }

    fn namespace(&mut self, json: Value, path: Path) -> Option<String> {
        self.text(json, path, has_non_colon_character)
    }

    /// A payload may carry any number of metrics that fits the request body: the buffer splits
    /// them into the requests CloudWatch accepts.
    fn metric_data(&mut self, json: Value, path: Path) -> Option<Vec<MetricDatum>> {
        self.array(json, path, Self::metric_datum)
    }

    fn metric_datum(&mut self, json: Value, path: Path) -> Option<MetricDatum> {
        let mut object = self.object(json, path)?;
        let metric_name = self.required(object.take("MetricName"), Self::identifier);
        let unit = self.required(object.take("Unit"), Self::unit);
        let value = self.optional(object.take("Value"), Self::number);
        let values = self.optional(object.take("Values"), Self::numbers);
        let counts = self.optional(object.take("Counts"), Self::numbers);
        let dimensions = self.optional(object.take("Dimensions"), Self::dimensions);
        let storage_resolution =
            self.optional(object.take("StorageResolution"), Self::storage_resolution);

        // `StatisticValues` and `Timestamp` were never validated, only forwarded to CloudWatch.
        let statistic_values = object.take("StatisticValues").value.map(statistic_set);
        let timestamp = object.take("Timestamp").value;
        let Some(timestamp) = metric_timestamp(timestamp, self.received_at) else {
            warn!(metric = %path, "Dropped a metric with an unsupported Timestamp");
            return None;
        };

        Some(
            MetricDatum::builder()
                .set_metric_name(metric_name)
                .set_unit(unit)
                .set_value(value)
                .set_values(values)
                .set_counts(counts)
                .set_dimensions(dimensions)
                .set_storage_resolution(storage_resolution)
                .set_statistic_values(statistic_values)
                .timestamp(timestamp)
                .build(),
        )
    }

    fn dimensions(&mut self, json: Value, path: Path) -> Option<Vec<Dimension>> {
        self.limit_items(&json, path, MAX_DIMENSIONS_PER_METRIC);
        self.array(json, path, Self::dimension)
    }

    fn dimension(&mut self, json: Value, path: Path) -> Option<Dimension> {
        let mut object = self.object(json, path)?;
        let name = self.required(object.take("Name"), Self::identifier);
        let value = self.required(object.take("Value"), Self::identifier);
        Some(Dimension::builder().set_name(name).set_value(value).build())
    }

    fn unit(&mut self, json: Value, path: Path) -> Option<StandardUnit> {
        let unit = json.as_str().filter(|unit| UNITS.contains(unit));
        if unit.is_none() {
            let allowed = UNITS.join(", ");
            self.errors.push(format!(
                "The '{path}' field value '{allowed}' does not match any of the allowed values."
            ));
        }
        unit.map(StandardUnit::from)
    }

    fn storage_resolution(&mut self, json: Value, path: Path) -> Option<i32> {
        let seconds = self.number(json, path)?;
        if seconds <= 0.0 {
            self.errors
                .push(format!("The '{path}' field must be a positive number."));
        }
        // CloudWatch only takes whole seconds, so a fraction is cut off here.
        Some(seconds as i32)
    }

    fn identifier(&mut self, json: Value, path: Path) -> Option<String> {
        self.text(json, path, is_identifier)
    }

    /// A string of 1 to 255 UTF-16 code units that satisfies `matches_pattern`.
    fn text(
        &mut self,
        json: Value,
        path: Path,
        matches_pattern: fn(&str) -> bool,
    ) -> Option<String> {
        let Value::String(text) = json else {
            self.errors
                .push(format!("The '{path}' field must be a string."));
            return None;
        };
        // Lengths were always measured the JavaScript way, in UTF-16 code units.
        let length = text.encode_utf16().count();
        if length < MIN_TEXT_LENGTH {
            self.errors.push(format!(
                "The '{path}' field length must be greater than or equal to {MIN_TEXT_LENGTH} characters long."
            ));
        }
        if length > MAX_TEXT_LENGTH {
            self.errors.push(format!(
                "The '{path}' field length must be less than or equal to {MAX_TEXT_LENGTH} characters long."
            ));
        }
        if !matches_pattern(&text) {
            self.errors.push(format!(
                "The '{path}' field fails to match the required pattern."
            ));
        }
        Some(text)
    }

    fn numbers(&mut self, json: Value, path: Path) -> Option<Vec<f64>> {
        self.array(json, path, Self::number)
    }

    fn number(&mut self, json: Value, path: Path) -> Option<f64> {
        let number = json.as_f64();
        if number.is_none() {
            self.errors
                .push(format!("The '{path}' field must be a number."));
        }
        number
    }

    /// Parses every item of an array with `parse_item`.
    fn array<T>(
        &mut self,
        json: Value,
        path: Path,
        mut parse_item: impl FnMut(&mut Self, Value, Path) -> Option<T>,
    ) -> Option<Vec<T>> {
        let Value::Array(items) = json else {
            self.errors
                .push(format!("The '{path}' field must be an array."));
            return None;
        };
        let mut parsed = Vec::with_capacity(items.len());
        for (index, item) in items.into_iter().enumerate() {
            if item.is_null() {
                // A null item has always been reported against the array, without its index.
                self.report_missing(path);
            } else {
                parsed.extend(parse_item(self, item, Path::Index(&path, index)));
            }
        }
        Some(parsed)
    }

    /// Reports an array that is too long. Its items are still validated afterwards.
    fn limit_items(&mut self, json: &Value, path: Path, max_items: usize) {
        if json.as_array().is_some_and(|items| items.len() > max_items) {
            self.errors.push(format!(
                "The '{path}' field must contain less than or equal to {max_items} items."
            ));
        }
    }

    fn object<'a>(&mut self, json: Value, path: Path<'a>) -> Option<Object<'a>> {
        let Value::Object(fields) = json else {
            self.errors.push(format!("The '{path}' must be an Object."));
            return None;
        };
        Some(Object { fields, path })
    }

    /// Applies `rule` to a field that must be present.
    fn required<T>(
        &mut self,
        field: Field,
        rule: impl FnOnce(&mut Self, Value, Path) -> Option<T>,
    ) -> Option<T> {
        match field.value {
            Some(value) => rule(self, value, field.path),
            None => {
                self.report_missing(field.path);
                None
            }
        }
    }

    /// Applies `rule` to a field that may be left out.
    fn optional<T>(
        &mut self,
        field: Field,
        rule: impl FnOnce(&mut Self, Value, Path) -> Option<T>,
    ) -> Option<T> {
        rule(self, field.value?, field.path)
    }

    fn report_missing(&mut self, path: Path) {
        self.errors.push(format!("The '{path}' field is required."));
    }
}

/// A JSON object whose fields are taken out one by one as they are parsed.
struct Object<'a> {
    fields: Map<String, Value>,
    path: Path<'a>,
}

impl Object<'_> {
    fn take(&mut self, name: &'static str) -> Field<'_> {
        Field::new(self.fields.remove(name), Path::Field(&self.path, name))
    }
}

/// A value and where it was found. A JSON `null` counts as no value at all.
struct Field<'a> {
    value: Option<Value>,
    path: Path<'a>,
}

impl<'a> Field<'a> {
    fn new(value: Option<Value>, path: Path<'a>) -> Self {
        Self {
            value: value.filter(|value| !value.is_null()),
            path,
        }
    }
}

/// The location of a value inside a payload, displayed like `MetricData[0].Dimensions[1].Name`.
///
/// Segments point at their parent on the stack, so tracking the location of every value costs
/// nothing unless an error message is actually written.
#[derive(Clone, Copy)]
enum Path<'a> {
    Root,
    Field(&'a Path<'a>, &'static str),
    Index(&'a Path<'a>, usize),
}

impl fmt::Display for Path<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Path::Root => Ok(()),
            Path::Field(Path::Root, name) => formatter.write_str(name),
            Path::Field(parent, name) => write!(formatter, "{parent}.{name}"),
            Path::Index(parent, index) => write!(formatter, "{parent}[{index}]"),
        }
    }
}

/// Whether `text` is a metric or dimension identifier: `/^[a-zA-Z0-9-_./]+$/`.
fn is_identifier(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte))
}

/// The namespace pattern `[^:].*` was never anchored, so it only rejects text made of colons.
fn has_non_colon_character(namespace: &str) -> bool {
    namespace.chars().any(|character| character != ':')
}

/// Reads `StatisticValues`, keeping the statistics that are numbers.
fn statistic_set(json: Value) -> StatisticSet {
    let statistic = |name: &str| json.get(name).and_then(Value::as_f64);
    StatisticSet::builder()
        .set_sample_count(statistic("SampleCount"))
        .set_sum(statistic("Sum"))
        .set_minimum(statistic("Minimum"))
        .set_maximum(statistic("Maximum"))
        .build()
}

/// Reads `Timestamp`: an RFC 3339 string or milliseconds since the Unix epoch.
///
/// Returns `received_at` when the metric has no timestamp of its own, which includes the values
/// JavaScript treats as false. Returns `None` for a timestamp that cannot be understood.
fn metric_timestamp(json: Option<Value>, received_at: DateTime) -> Option<DateTime> {
    match json {
        None | Some(Value::Bool(false)) => Some(received_at),
        Some(Value::String(text)) if text.is_empty() => Some(received_at),
        Some(Value::String(text)) => {
            DateTime::from_str(&text, DateTimeFormat::DateTimeWithOffset).ok()
        }
        Some(Value::Number(millis)) => millis.as_f64().map(|millis| match millis as i64 {
            0 => received_at,
            millis => DateTime::from_millis(millis),
        }),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests;
