# CloudWatch Metrics Reporter

This application, written in Rust, sets up an HTTP server that listens for POST requests containing AWS CloudWatch metric data and sends the data to AWS CloudWatch API.

## When to Use It

The gateway turns CloudWatch into a metrics system that anything able to send an HTTP request can write to. If you already run on AWS, that gives you custom metrics, dashboards and alarms without subscribing to a separate monitoring product and without running a metrics server of your own.

- **Scripts, cron jobs and CI pipelines.** One `curl` call records a metric. The job needs no AWS SDK and no AWS credentials.
- **Many small services.** Only the gateway holds the `cloudwatch:PutMetricData` permission. Each service posts JSON to it, in any language.
- **Web front ends.** Every response carries CORS headers, so a page can post metrics from the browser.
- **Short-lived processes.** A process that exits after a few seconds cannot collect its metrics into large requests. The gateway does that across all of its clients.
- **Devices and legacy applications** for which there is no AWS SDK.

What you pay for is CloudWatch itself: custom metrics and `PutMetricData` requests, see [CloudWatch pricing](https://aws.amazon.com/cloudwatch/pricing/). The gateway keeps the request part low: it packs the metrics of all its clients into requests of up to 1000 metrics each.

The gateway does not authenticate its clients. Run it inside your own network, or behind a proxy that does.

## How It Works

The server listens on the `/metrics` endpoint for POST requests. When it receives a request, it parses the body as JSON and expects it to conform to the `PutMetricDataCommandInput` format required by AWS CloudWatch. If the request is valid, it answers `202 Accepted` and keeps the metric data in memory.

The buffered metric data is sent to CloudWatch using the AWS SDK. As soon as 1000 metrics of one namespace are waiting, which is the most CloudWatch takes in one request, they are sent at once. Everything else is sent once per flush interval, and one last time when the server stops.

## Docker Hub Repository

We have a [Docker Hub repository](https://hub.docker.com/r/akazakou/aws-cloudwatch-metrics-http-gateway) available with Docker images for this application. You can pull the image from Docker Hub using the following command:

```bash
docker pull akazakou/aws-cloudwatch-metrics-http-gateway:latest
docker run --env-file ~/.env --rm -p 3000:3000 akazakou/aws-cloudwatch-metrics-http-gateway:latest
```

This will allow you to run the application in a Docker container without needing to manually build the image.

The image of the latest release is built again whenever its base image gets an update, so `latest` and the tag of that version always carry the current fixes of the base image. Pull by digest if you need an image that never changes.

## Source Code

The source code for this application is available on GitHub. You can clone the repository, explore the code, and contribute to the project:

[aws-cloudwatch-metrics-http-gateway on GitHub](https://github.com/dark-mechanicum/aws-cloudwatch-metrics-http-gateway)

## Supported Environment Variables

- `PORT` [default: 3000] - Port a server will listen
- `METRICS_FLUSH_INTERVAL` [default: 30000] - How often flush metrics to the AWS CLoudWatch API in Milliseconds
- `MAX_BODY_SIZE` [default: 1048576] - The largest request body the server accepts, in bytes. The default is the one of nginx, 1 MB
- `MEMORY_LIMIT` [default: a quarter of the memory of the container or the host] - How much memory the metrics may take, in megabytes. See [Behaviour Under Load](#behaviour-under-load)
- `CLOUDWATCH_REQUEST_TIMEOUT` [default: 30000] - How long one attempt to send metrics to CloudWatch may take, in milliseconds
- `DEBUG` [default: not set] - Set it to any value to enable detailed logging

## Required AWS Permissions

To allow the execution of the application that interacts with AWS CloudWatch, the following policy permissions should be defined:

- `cloudwatch:PutMetricData`: Allows the application to publish metric data points to Amazon CloudWatch.

Here is an example of an IAM policy that grants the necessary permissions:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["cloudwatch:PutMetricData"],
      "Resource": "*"
    }
  ]
}
```

Ensure that you attach this policy to the IAM role or user that is used to execute the application.

## Sending Metric Data

To send metric data to the server, make a POST request to `http://localhost:3000/metrics` with a JSON payload conforming to the `PutMetricDataCommandInput` format.

Example payload:

```json
{
  "Namespace": "MyApp",
  "MetricData": [
    {
      "MetricName": "Requests",
      "Dimensions": [{ "Name": "ServiceName", "Value": "UserService" }],
      "Value": 1,
      "Unit": "Count"
    }
  ]
}
```

## Sending batch metrics in one request

The server now supports a new endpoint `/batch` that allows for batch processing of metric data. This endpoint accepts a POST request with an array of `PutMetricDataCommandInput` objects. Each object in the array represents a separate batch of metric data to be sent to CloudWatch. To use this endpoint, send your POST request to `http://localhost:3000/batch`

Example payload for `/batch` endpoint:

```json
[
  {
    "Namespace": "MyApp",
    "MetricData": [
      {
        "MetricName": "Requests",
        "Dimensions": [{ "Name": "ServiceName", "Value": "UserService" }],
        "Value": 1,
        "Unit": "Count"
      }
    ]
  },
  {
    "Namespace": "MyApp",
    "MetricData": [
      {
        "MetricName": "Errors",
        "Dimensions": [{ "Name": "ServiceName", "Value": "UserService" }],
        "Value": 0,
        "Unit": "Count"
      }
    ]
  }
]
```

A request is answered with `400 Bad Request` and a JSON body `{"error": "..."}` that describes every problem when its payload is not valid. For the `/batch` endpoint the valid objects of such a request are still accepted.

## Behaviour Under Load

**Large requests.** A request body larger than `MAX_BODY_SIZE` is answered with `413 Payload Too Large`. Within that size a payload may carry any number of metrics: the gateway splits them into requests of at most 1000 metrics and at most 1 MB, which is what CloudWatch accepts.

**Memory.** The gateway counts the memory its metrics take, from the request that is being parsed until CloudWatch has confirmed the upload. A request is answered with `507 Insufficient Storage` and nothing of it is kept when:

- the metrics already take 95% of `MEMORY_LIMIT`, or
- the request would not fit into what is left. While a request is parsed it needs about 32 times the size of its body, far more than its metrics take afterwards.

Clients should send the request again later. The server accepts requests again as soon as an upload has made room, and it logs how many requests it refused once per flush interval. `/healthcheck` keeps answering `200 OK` meanwhile, so that an orchestrator does not restart a gateway that still holds metrics.

`MEMORY_LIMIT` counts the estimated size of the metrics, not the memory of the process, which is larger. Set it to a quarter of the memory the gateway may use, or to half of it when requests are small. Measured in a container of 256 MB with the default limit of 64 MB:

| Load | Largest memory of the process |
| --- | --- |
| One client fills the buffer while CloudWatch does not answer | 86 MB |
| 32 clients keep sending requests of 1 MB each | 146 MB |

On Linux with glibc, which the Docker image uses, the gateway returns freed memory to the system every 10 seconds. In the first test above the process was back at 16 MB within 7 seconds after CloudWatch answered again.

**CloudWatch failures.** An upload that fails is sent again up to 10 times. Between the attempts the gateway waits, twice as long each time up to 20 seconds, starting at one second when CloudWatch throttles and at 50 milliseconds otherwise. An attempt that gets no answer within `CLOUDWATCH_REQUEST_TIMEOUT` counts as failed. After the tenth retry the metrics of that request are dropped and an error is logged. A request that CloudWatch refuses as invalid or unauthorized is not sent again.

## Health Check

`GET /healthcheck` answers `200 OK` while the server is running.

## Graceful Shutdown

The server can be stopped gracefully by sending a `SIGTERM` or `SIGINT` signal. This will allow the server to finish processing any ongoing requests and to send the buffered metrics to CloudWatch before shutting down.

While CloudWatch cannot be reached, the retries make this take several minutes. Give the gateway that long before it is killed, or the metrics that are still buffered are lost.

## Running the Server Locally

- [Rust](https://www.rust-lang.org/tools/install) installed on your local machine.
- AWS credentials configured locally, which the AWS SDK can use to authenticate with AWS CloudWatch.

1. Clone the repository to your local machine.
2. Navigate to the directory where you cloned the repository.
3. Start the server by running `cargo run --release`

The server will start listening on port 3000 by default, or on the port specified by the `PORT` environment variable if it is set.

## Detailed Logging
If you need more insight into what's happening with your requests and operations, you can enable detailed logging. To do this, simply set the `DEBUG` environment variable before starting the server. With this enabled, you'll get a more comprehensive view of how your application is functioning.

## Local Docker Development

Create `.env` file with `AWS_REGION`, `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` values to allow run that code in the docker container (see `.env.example`).

```bash
docker build -t aws-cloudwatch-metrics-http-gateway:latest .
docker run --rm -p 3000:3000 --env-file .env aws-cloudwatch-metrics-http-gateway:latest
```

## Tests

`cargo test` runs everything and needs no AWS access:

- Unit tests live next to the code they test, in `src/tests.rs` and `src/*/tests.rs`. They cover payload validation, the HTTP API on a local socket, buffering and uploading against a fake CloudWatch API, configuration, and shutdown.
- `tests/process.rs` runs the real binary: environment variables, signals, exit codes, and an upload over real HTTP to a local stand-in for CloudWatch.
- `tests/parity.rs` replays the requests recorded from the original TypeScript gateway in `tests/parity/corpus.json` and compares every response with the recorded one.

Test coverage is measured with [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov):

```bash
cargo coverage                      # lines, functions and regions
cargo +nightly coverage --branch    # branches as well, needs a nightly toolchain
```

## Notes

- Ensure that your AWS credentials have the necessary permissions to put metric data to CloudWatch.
- The server logs errors and debug information to the console as JSON lines.
