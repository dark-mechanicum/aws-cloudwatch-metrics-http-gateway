//! Unit tests for payload parsing. The expected error messages are the ones the TypeScript
//! gateway returned; `tests/parity/corpus.json` holds the recording they were taken from.

use aws_sdk_cloudwatch::primitives::DateTime;
use aws_sdk_cloudwatch::types::{Dimension, MetricDatum, StandardUnit, StatisticSet};
use serde_json::{Value, json};

use super::{MetricsPayload, Path, has_non_colon_character, is_identifier};
use crate::test_support::{Logs, received_at};

const UNIT_ERROR: &str = "The 'MetricData[0].Unit' field value 'Seconds, Microseconds, \
    Milliseconds, Bytes, Kilobytes, Megabytes, Gigabytes, Terabytes, Bits, Kilobits, Megabits, \
    Gigabits, Terabits, Percent, Count, Bytes/Second, Kilobytes/Second, Megabytes/Second, \
    Gigabytes/Second, Terabytes/Second, Bits/Second, Kilobits/Second, Megabits/Second, \
    Gigabits/Second, Terabits/Second, Count/Second, None' does not match any of the allowed \
    values.";

fn parse(json: Value) -> Result<MetricsPayload, Vec<String>> {
    MetricsPayload::parse(json, received_at())
}

/// A payload around `metric_data`.
fn payload(metric_data: Value) -> Value {
    json!({ "Namespace": "MyApp", "MetricData": metric_data })
}

/// A valid metric with one more `field`, or with that field replaced.
fn datum_with(field: &str, value: Value) -> Value {
    let mut datum = json!({ "MetricName": "Requests", "Unit": "Count", "Value": 1 });
    datum[field] = value;
    datum
}

/// The metrics a payload around `metric_data` is parsed into.
fn metrics(metric_data: Value) -> Vec<MetricDatum> {
    let payload = parse(payload(metric_data)).expect("payload is accepted");
    payload.metric_data
}

/// The only metric of a payload that holds just `datum`.
fn metric(datum: Value) -> MetricDatum {
    let mut metrics = metrics(json!([datum]));
    assert_eq!(metrics.len(), 1, "exactly one metric is parsed");
    metrics.remove(0)
}

fn errors(json: Value) -> Vec<String> {
    parse(json).expect_err("payload is rejected")
}

/// The errors of a payload that holds just `datum`.
fn datum_errors(datum: Value) -> Vec<String> {
    errors(payload(json!([datum])))
}

/// A valid metric as the parser builds it, for comparing whole metrics.
fn expected_metric() -> aws_sdk_cloudwatch::types::builders::MetricDatumBuilder {
    MetricDatum::builder()
        .metric_name("Requests")
        .unit(StandardUnit::Count)
        .value(1.0)
        .timestamp(received_at())
}

#[test]
fn parses_the_namespace_and_every_metric_in_order() {
    let json = json!({
        "Namespace": "MyApp",
        "MetricData": [
            { "MetricName": "First", "Unit": "Count", "Value": 1 },
            { "MetricName": "Second", "Unit": "Bytes", "Value": 2.5 },
        ],
    });

    let payload = parse(json).expect("payload is accepted");

    assert_eq!(payload.namespace, "MyApp");
    let first = expected_metric().metric_name("First").build();
    let second = expected_metric()
        .metric_name("Second")
        .unit(StandardUnit::Bytes)
        .value(2.5)
        .build();
    assert_eq!(payload.metric_data, [first, second]);
}

#[test]
fn parses_every_field_of_a_metric() {
    let datum = json!({
        "MetricName": "latency.p99/total_ms-1",
        "Unit": "Milliseconds",
        "Value": 12.5,
        "Values": [1, 2.5, 3],
        "Counts": [4, 5, 6],
        "Dimensions": [
            { "Name": "Service", "Value": "api" },
            { "Name": "Env", "Value": "prod" },
        ],
        "StorageResolution": 1,
        "Timestamp": "2024-05-06T07:08:09.123Z",
        "StatisticValues": { "SampleCount": 4, "Sum": 10, "Minimum": 1, "Maximum": 5 },
    });

    let expected = MetricDatum::builder()
        .metric_name("latency.p99/total_ms-1")
        .unit(StandardUnit::Milliseconds)
        .value(12.5)
        .set_values(Some(vec![1.0, 2.5, 3.0]))
        .set_counts(Some(vec![4.0, 5.0, 6.0]))
        .dimensions(Dimension::builder().name("Service").value("api").build())
        .dimensions(Dimension::builder().name("Env").value("prod").build())
        .storage_resolution(1)
        .timestamp(DateTime::from_millis(1_714_979_289_123))
        .statistic_values(
            StatisticSet::builder()
                .sample_count(4.0)
                .sum(10.0)
                .minimum(1.0)
                .maximum(5.0)
                .build(),
        )
        .build();
    assert_eq!(metric(datum), expected);
}

#[test]
fn accepts_a_payload_without_metrics() {
    let payload = parse(payload(json!([]))).expect("payload is accepted");

    assert!(payload.metric_data.is_empty());
}

#[test]
fn ignores_unknown_fields() {
    let json = json!({
        "Namespace": "MyApp",
        "Unknown": true,
        "MetricData": [datum_with("Extra", json!({ "a": 1 }))],
    });

    let payload = parse(json).expect("payload is accepted");

    assert_eq!(payload.metric_data, [expected_metric().build()]);
}

#[test]
fn treats_null_optional_fields_as_absent() {
    let datum = json!({
        "MetricName": "Requests",
        "Unit": "Count",
        "Value": null,
        "Values": null,
        "Counts": null,
        "Dimensions": null,
        "StorageResolution": null,
        "StatisticValues": null,
        "Timestamp": null,
    });

    let expected = expected_metric().set_value(None).build();
    assert_eq!(metric(datum), expected);
}

#[test]
fn rejects_a_payload_that_is_not_an_object() {
    let cases = [
        (json!(null), "The '' field is required."),
        (json!(5), "The '' must be an Object."),
        (json!("text"), "The '' must be an Object."),
        (json!(true), "The '' must be an Object."),
        (json!([]), "The '' must be an Object."),
    ];
    for (json, expected) in cases {
        assert_eq!(errors(json.clone()), [expected], "payload: {json}");
    }
}

#[test]
fn reports_missing_fields_of_a_payload_in_schema_order() {
    let expected = [
        "The 'MetricData' field is required.",
        "The 'Namespace' field is required.",
    ];

    assert_eq!(errors(json!({})), expected);
}

#[test]
fn rejects_invalid_namespaces() {
    let too_short =
        "The 'Namespace' field length must be greater than or equal to 1 characters long.";
    let too_long =
        "The 'Namespace' field length must be less than or equal to 255 characters long.";
    let pattern = "The 'Namespace' field fails to match the required pattern.";
    let cases = [
        (json!(null), vec!["The 'Namespace' field is required."]),
        (json!(5), vec!["The 'Namespace' field must be a string."]),
        (json!(""), vec![too_short, pattern]),
        (json!(":::"), vec![pattern]),
        (json!("n".repeat(256)), vec![too_long]),
        // 128 characters, but 256 UTF-16 code units.
        (json!("😀".repeat(128)), vec![too_long]),
    ];
    for (namespace, expected) in cases {
        let json = json!({ "Namespace": namespace, "MetricData": [] });
        assert_eq!(errors(json), expected, "namespace: {namespace}");
    }
}

#[test]
fn accepts_namespaces_the_unanchored_pattern_lets_through() {
    let long = "n".repeat(255);
    let cases = [":abc", "a:b", "Приложение/メトリクス", "\n", long.as_str()];
    for namespace in cases {
        let json = json!({ "Namespace": namespace, "MetricData": [] });
        let payload = parse(json).expect("payload is accepted");
        assert_eq!(payload.namespace, namespace);
    }
}

#[test]
fn rejects_metric_data_that_is_not_an_array() {
    let expected = ["The 'MetricData' field must be an array."];
    for metric_data in [json!({}), json!("x"), json!(5)] {
        assert_eq!(
            errors(payload(metric_data.clone())),
            expected,
            "metric data: {metric_data}"
        );
    }
}

#[test]
fn accepts_at_most_1000_metrics() {
    let datum = datum_with("Value", json!(1));

    let accepted = metrics(json!(vec![datum.clone(); 1000]));
    let rejected = errors(payload(json!(vec![datum; 1001])));

    assert_eq!(accepted.len(), 1000);
    assert_eq!(
        rejected,
        ["The 'MetricData' field must contain less than or equal to 1000 items."]
    );
}

#[test]
fn validates_the_items_of_an_array_that_is_too_long() {
    let mut metric_data = vec![datum_with("Value", json!(1)); 1001];
    metric_data[1000] = json!(5);

    let expected = [
        "The 'MetricData' field must contain less than or equal to 1000 items.",
        "The 'MetricData[1000]' must be an Object.",
    ];
    assert_eq!(errors(payload(json!(metric_data))), expected);
}

#[test]
fn reports_array_items_by_index_except_null_ones() {
    let expected = [
        "The 'MetricData[0]' must be an Object.",
        "The 'MetricData' field is required.",
        "The 'MetricData[2]' must be an Object.",
        "The 'MetricData[3]' must be an Object.",
    ];

    assert_eq!(errors(payload(json!([5, null, "x", []]))), expected);
}

#[test]
fn rejects_invalid_metric_names() {
    let field = "The 'MetricData[0].MetricName' field";
    let too_short = format!("{field} length must be greater than or equal to 1 characters long.");
    let too_long = format!("{field} length must be less than or equal to 255 characters long.");
    let pattern = format!("{field} fails to match the required pattern.");
    let cases = [
        (json!(null), vec![format!("{field} is required.")]),
        (json!(7), vec![format!("{field} must be a string.")]),
        (json!(""), vec![too_short, pattern.clone()]),
        (json!("m".repeat(256)), vec![too_long]),
        (json!("a b"), vec![pattern.clone()]),
        (json!("abc\n"), vec![pattern.clone()]),
        (json!("métrique"), vec![pattern]),
    ];
    for (metric_name, expected) in cases {
        let datum = datum_with("MetricName", metric_name.clone());
        assert_eq!(datum_errors(datum), expected, "metric name: {metric_name}");
    }
}

#[test]
fn accepts_metric_names_of_identifier_characters() {
    let long = "m".repeat(255);
    for metric_name in ["latency.p99/total_ms-1", "A", "0", long.as_str()] {
        let parsed = metric(datum_with("MetricName", json!(metric_name)));
        assert_eq!(parsed.metric_name(), Some(metric_name));
    }
}

#[test]
fn requires_a_known_unit() {
    let required = "The 'MetricData[0].Unit' field is required.";
    let cases = [
        (json!(null), required),
        (json!("Furlongs"), UNIT_ERROR),
        (json!("count"), UNIT_ERROR),
        (json!(5), UNIT_ERROR),
    ];
    for (unit, expected) in cases {
        let datum = datum_with("Unit", unit.clone());
        assert_eq!(datum_errors(datum), [expected], "unit: {unit}");
    }
}

#[test]
fn accepts_every_unit_cloudwatch_knows() {
    let units = StandardUnit::values();
    assert_eq!(units.len(), 27, "CloudWatch has 27 units");
    for unit in units {
        let parsed = metric(datum_with("Unit", json!(unit)));
        assert_eq!(parsed.unit().map(StandardUnit::as_str), Some(*unit));
    }
}

#[test]
fn rejects_values_that_are_not_numbers() {
    let expected = ["The 'MetricData[0].Value' field must be a number."];
    for value in [json!("1"), json!(true), json!({}), json!([1])] {
        let datum = datum_with("Value", value.clone());
        assert_eq!(datum_errors(datum), expected, "value: {value}");
    }
}

#[test]
fn reads_values_as_doubles_like_javascript() {
    let cases = [
        (json!(1), 1.0),
        (json!(-3), -3.0),
        (json!(0.1), 0.1),
        (json!(-1.5e-7), -1.5e-7),
        // Above 2^53 an integer is rounded to the nearest double.
        (json!(9_007_199_254_740_993_u64), 9_007_199_254_740_992.0),
    ];
    for (value, expected) in cases {
        let parsed = metric(datum_with("Value", value.clone()));
        assert_eq!(parsed.value(), Some(expected), "value: {value}");
    }
}

#[test]
fn rejects_invalid_number_lists() {
    let cases = [
        (
            datum_with("Values", json!(5)),
            vec!["The 'MetricData[0].Values' field must be an array."],
        ),
        (
            datum_with("Values", json!([1, "two", null, 4])),
            vec![
                "The 'MetricData[0].Values[1]' field must be a number.",
                "The 'MetricData[0].Values' field is required.",
            ],
        ),
        (
            datum_with("Counts", json!("x")),
            vec!["The 'MetricData[0].Counts' field must be an array."],
        ),
        (
            datum_with("Counts", json!([true])),
            vec!["The 'MetricData[0].Counts[0]' field must be a number."],
        ),
    ];
    for (datum, expected) in cases {
        assert_eq!(datum_errors(datum.clone()), expected, "metric: {datum}");
    }
}

#[test]
fn rejects_invalid_dimensions() {
    let field = "The 'MetricData[0].Dimensions";
    let cases = [
        (
            json!({ "Name": "a", "Value": "b" }),
            vec![format!("{field}' field must be an array.")],
        ),
        (
            json!(["x", null, 3]),
            vec![
                format!("{field}[0]' must be an Object."),
                format!("{field}' field is required."),
                format!("{field}[2]' must be an Object."),
            ],
        ),
        (
            json!([{}]),
            vec![
                format!("{field}[0].Name' field is required."),
                format!("{field}[0].Value' field is required."),
            ],
        ),
        (
            json!([{ "Name": "", "Value": "a b" }, { "Name": 5, "Value": "v".repeat(256) }]),
            vec![
                format!(
                    "{field}[0].Name' field length must be greater than or equal to 1 characters long."
                ),
                format!("{field}[0].Name' field fails to match the required pattern."),
                format!("{field}[0].Value' field fails to match the required pattern."),
                format!("{field}[1].Name' field must be a string."),
                format!(
                    "{field}[1].Value' field length must be less than or equal to 255 characters long."
                ),
            ],
        ),
    ];
    for (dimensions, expected) in cases {
        let datum = datum_with("Dimensions", dimensions.clone());
        assert_eq!(datum_errors(datum), expected, "dimensions: {dimensions}");
    }
}

#[test]
fn accepts_at_most_30_dimensions() {
    let dimension = json!({ "Name": "n", "Value": "v" });

    let accepted = metric(datum_with("Dimensions", json!(vec![dimension.clone(); 30])));
    let rejected = datum_errors(datum_with("Dimensions", json!(vec![dimension; 31])));

    assert_eq!(accepted.dimensions().len(), 30);
    assert_eq!(
        rejected,
        ["The 'MetricData[0].Dimensions' field must contain less than or equal to 30 items."]
    );
}

#[test]
fn rejects_storage_resolutions_that_are_not_positive_numbers() {
    let positive = "The 'MetricData[0].StorageResolution' field must be a positive number.";
    let number = "The 'MetricData[0].StorageResolution' field must be a number.";
    let cases = [
        (json!(0), positive),
        (json!(-1), positive),
        (json!("1"), number),
    ];
    for (resolution, expected) in cases {
        let datum = datum_with("StorageResolution", resolution.clone());
        assert_eq!(
            datum_errors(datum),
            [expected],
            "storage resolution: {resolution}"
        );
    }
}

#[test]
fn cuts_a_storage_resolution_down_to_whole_seconds() {
    for (resolution, expected) in [(json!(1), 1), (json!(60), 60), (json!(60.5), 60)] {
        let parsed = metric(datum_with("StorageResolution", resolution.clone()));
        assert_eq!(
            parsed.storage_resolution(),
            Some(expected),
            "storage resolution: {resolution}"
        );
    }
}

#[test]
fn reports_every_error_of_a_payload_in_schema_order() {
    let json = json!({
        "Namespace": ":",
        "MetricData": [
            {
                "StorageResolution": 0,
                "Dimensions": "x",
                "Counts": 1,
                "Values": 2,
                "Value": "v",
                "Unit": "Bad",
                "MetricName": "",
            },
            { "MetricName": "Requests", "Unit": "Count", "Value": 1 },
            { "MetricName": "ok", "Unit": "Count", "Dimensions": [{ "Value": "v" }, { "Name": "n" }] },
        ],
    });

    let expected = [
        "The 'MetricData[0].MetricName' field length must be greater than or equal to 1 characters long.",
        "The 'MetricData[0].MetricName' field fails to match the required pattern.",
        UNIT_ERROR,
        "The 'MetricData[0].Value' field must be a number.",
        "The 'MetricData[0].Values' field must be an array.",
        "The 'MetricData[0].Counts' field must be an array.",
        "The 'MetricData[0].Dimensions' field must be an array.",
        "The 'MetricData[0].StorageResolution' field must be a positive number.",
        "The 'MetricData[2].Dimensions[0].Name' field is required.",
        "The 'MetricData[2].Dimensions[1].Value' field is required.",
        "The 'Namespace' field fails to match the required pattern.",
    ];
    assert_eq!(errors(json), expected);
}

#[test]
fn forwards_the_statistic_values_that_are_numbers() {
    let complete = StatisticSet::builder()
        .sample_count(2.0)
        .sum(3.0)
        .minimum(1.0)
        .maximum(2.0)
        .build();
    let partial = StatisticSet::builder().sample_count(2.0).build();
    let empty = StatisticSet::builder().build();
    let cases = [
        (
            json!({ "SampleCount": 2, "Sum": 3, "Minimum": 1, "Maximum": 2 }),
            complete,
        ),
        (
            json!({ "SampleCount": 2, "Sum": "3", "Minimum": null }),
            partial,
        ),
        (json!("not an object"), empty),
    ];
    for (statistic_values, expected) in cases {
        let parsed = metric(datum_with("StatisticValues", statistic_values.clone()));
        assert_eq!(
            parsed.statistic_values(),
            Some(&expected),
            "statistic values: {statistic_values}"
        );
    }
}

#[test]
fn stamps_metrics_without_a_timestamp_with_the_receive_time() {
    let without_timestamp = json!({ "MetricName": "Requests", "Unit": "Count" });
    assert_eq!(metric(without_timestamp).timestamp(), Some(&received_at()));

    // Everything JavaScript treats as false means "no timestamp".
    for timestamp in [json!(null), json!(false), json!(""), json!(0), json!(0.0)] {
        let parsed = metric(datum_with("Timestamp", timestamp.clone()));
        assert_eq!(
            parsed.timestamp(),
            Some(&received_at()),
            "timestamp: {timestamp}"
        );
    }
}

#[test]
fn reads_timestamps_as_rfc_3339_or_epoch_milliseconds() {
    let cases = [
        (json!("2024-05-06T07:08:09.123Z"), 1_714_979_289_123),
        (json!("2024-05-06T07:08:09Z"), 1_714_979_289_000),
        (json!("2024-05-06T09:08:09+02:00"), 1_714_979_289_000),
        (json!(1_714_979_289_123_i64), 1_714_979_289_123),
        (json!(1_714_979_289_123.9), 1_714_979_289_123),
        (json!(-1000), -1000),
    ];
    for (timestamp, expected_millis) in cases {
        let parsed = metric(datum_with("Timestamp", timestamp.clone()));
        let expected = DateTime::from_millis(expected_millis);
        assert_eq!(
            parsed.timestamp(),
            Some(&expected),
            "timestamp: {timestamp}"
        );
    }
}

#[test]
fn drops_a_metric_with_an_unsupported_timestamp_and_keeps_the_others() {
    let unsupported = [
        json!("not-a-date"),
        json!("2024-05-06"),
        json!("2024-05-06T07:08:09"),
        json!(true),
        json!([2024]),
        json!({}),
    ];
    for timestamp in unsupported {
        let (logs, _guard) = Logs::capture();
        let dropped = datum_with("Timestamp", timestamp.clone());
        let kept = datum_with("MetricName", json!("Neighbour"));

        let parsed = metrics(json!([dropped, kept]));

        let neighbour = expected_metric().metric_name("Neighbour").build();
        assert_eq!(parsed, [neighbour], "timestamp: {timestamp}");
        let warnings = logs.lines_with("Dropped a metric with an unsupported Timestamp");
        assert_eq!(warnings.len(), 1, "timestamp: {timestamp}");
        assert_eq!(warnings[0]["metric"], "MetricData[0]");
        assert_eq!(warnings[0]["level"], "WARN");
    }
}

#[test]
fn displays_a_path_the_way_validation_errors_name_fields() {
    let root = Path::Root;
    let metric_data = Path::Field(&root, "MetricData");
    let third_metric = Path::Index(&metric_data, 2);
    let dimensions = Path::Field(&third_metric, "Dimensions");
    let first_dimension = Path::Index(&dimensions, 0);
    let name = Path::Field(&first_dimension, "Name");

    assert_eq!(root.to_string(), "");
    assert_eq!(metric_data.to_string(), "MetricData");
    assert_eq!(third_metric.to_string(), "MetricData[2]");
    assert_eq!(name.to_string(), "MetricData[2].Dimensions[0].Name");
}

#[test]
fn recognises_identifiers() {
    let cases = [
        ("abcXYZ019", true),
        ("a-b_c.d/e", true),
        ("", false),
        ("a b", false),
        ("a:b", false),
        ("abc\n", false),
        ("é", false),
    ];
    for (text, expected) in cases {
        assert_eq!(is_identifier(text), expected, "text: {text:?}");
    }
}

#[test]
fn finds_characters_other_than_colons() {
    let cases = [
        ("abc", true),
        (":abc", true),
        ("::x", true),
        ("", false),
        (":", false),
        (":::", false),
    ];
    for (text, expected) in cases {
        assert_eq!(has_non_colon_character(text), expected, "text: {text:?}");
    }
}
