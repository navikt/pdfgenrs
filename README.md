# pdfgenrs

![pdfgenrs logo](resources/pdfgenrs-logo.svg)

[![Build main](https://github.com/navikt/pdfgenrs/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/navikt/pdfgenrs/actions/workflows/build.yml)
![GitHub Release](https://img.shields.io/github/v/release/navikt/pdfgenrs)

Send JSON. Get a PDF. No browser required.

`pdfgenrs` is a Rust application for generating PDFs through an API. Typst](https://typst.app/) and image
generation use PDF/A-2a and PDF/UA-1 export settings simultaneously. HTML-to-PDF uses
a separate converter without these settings.

In our [CI benchmark](#performance-tests), **95% of Typst-to-PDF requests took
under 40 ms**. But when deployed we have seen numbers like 13 and 11 ms, so its fast!

See [ACCESSIBILITY.md](ACCESSIBILITY.md) for accessibility support, limitations,
template guidance, and document checks.

> [!NOTE]
> This project is tailored to Nav's [NAIS platform](https://doc.nais.io/), but it can be adapted to other environments with small changes (for example, health-check paths or OpenTelemetry/NAIS-specific configuration).

## One-minute demo

![One-minute demo: start pdfgenrs with Docker Compose, send synthetic JSON, and open the sample letter](resources/demo/one-minute-demo.gif)

### Reproduce the demo

Generate a Norwegian sample letter locally with Git, curl, and Docker with
[Compose](https://docs.docker.com/compose/install/) 2.23 or later. Use the
[Compose setup from `pdfgenrs-test`](https://github.com/navikt/pdfgenrs-test/blob/f18bedcfc78121237f52f7da45048f999f49430e/docker-compose.yml),
pinned to the revision used for this demo.

```bash
git clone https://github.com/navikt/pdfgenrs-test.git
cd pdfgenrs-test
git checkout --detach f18bedcfc78121237f52f7da45048f999f49430e
docker compose up --detach

curl --fail --silent --show-error \
  --retry 20 --retry-all-errors --retry-delay 1 \
  http://localhost:8080/internal/is_ready
```

The example uses port `8080`. The first start may take longer while Docker pulls
the `linux/amd64` image. Once the service says `I'm ready`, send this synthetic
JSON to the included `nav-brev/brev` template:

```bash
curl --fail --silent --show-error \
  http://localhost:8080/api/v1/genpdf/nav-brev/brev \
  --header 'Content-Type: application/json' \
  --data-binary @- --output sample-letter.pdf <<'JSON'
{
  "tittel": "Eksempelbrev: Bekreftelse på veiledningsmøte",
  "dato": "15. januar 2030",
  "saksnummer": "DEMO-001",
  "mottaker": {"navn": "Eksempel Mottaker"},
  "avsender": {"navn": "Eksempelkontoret", "saksbehandler": "Eksempelteamet"},
  "innhold": [
    "Vi bekrefter veiledningsmøtet ditt 22. januar 2030 kl. 10.00.",
    "Ta gjerne med spørsmål du vil snakke om. Du trenger ikke å sende inn dokumenter på forhånd.",
    "Dette er et eksempelbrev. Møtet og alle opplysningene i brevet er fiktive."
  ]
}
JSON
```

Open `sample-letter.pdf` or [download the sample letter (PDF)](resources/demo/sample-letter.pdf?raw=true).

<img src="resources/demo/sample-letter.png" alt="Screenshot of the sample letter confirming a fictional guidance meeting" width="420">

When you're done, stop the service from the `pdfgenrs-test` directory:

```bash
docker compose down
```

## Table of contents

- [One-minute demo](#one-minute-demo)
- [Quick start](#quick-start)
- [Technologies and tools](#technologies-and-tools)
- [Folder structure](#folder-structure)
- [API](#api)
- [Applications that use pdfgenrs](#applications-that-use-pdfgenrs)
- [Environment variables](#environment-variables)
- [Developing pdfgenrs](#developing-pdfgenrs)
- [Performance tests](#performance-tests)
- [Release](#release)
- [Contact](#contact)
- [Contributing](#contributing)

## Quick start

Most teams use `pdfgenrs` as a base image together with their own templates. The base image already includes default fonts.

1. Create a Dockerfile in your own repository:

```dockerfile
FROM ghcr.io/navikt/pdfgenrs:<release>

COPY templates /app/templates
```

Find the latest `<release>` in [GitHub Releases](https://github.com/navikt/pdfgenrs/releases).

2. Create the basic folder structure:

```bash
mkdir -p templates/your_appname
```

3. Add a Typst template (for example, `templates/your_appname/your_template.typ`):

```typst
#set document(title: "Example")
#set text(lang: "en")
#let data = json("/data/your_appname/your_template.json")

#data.key
```

4. (Optional) Add custom fonts or resources:

If your templates use custom fonts or reference resources (e.g., logos), add them to your Dockerfile:

```dockerfile
FROM ghcr.io/navikt/pdfgenrs:<release>

COPY templates /app/templates
COPY fonts /app/fonts
COPY resources /app/resources
```

Create the corresponding directories locally:

```bash
mkdir -p fonts resources
```

5. Build and start the container from the directory containing your Dockerfile:

```bash
docker build --tag your-app-pdfgenrs .
docker run --rm --name your-app-pdfgenrs -p 8080:8080 your-app-pdfgenrs
```

The container runs in the foreground. Stop it with Ctrl+C. Rebuild and restart it
after changing templates or bundled assets.

6. In another terminal, check readiness. Once it returns `200 OK`, run a request:

```bash
curl --fail --silent --show-error http://localhost:8080/internal/is_ready

curl --fail --silent --show-error \
  http://localhost:8080/api/v1/genpdf/your_appname/your_template \
  -H "Content-Type: application/json" \
  -d '{"key":"value"}' \
  --output output.pdf
```

### Example implementation

See the example project: https://github.com/navikt/pdfgenrs-test

## Technologies and tools

- [Rust](https://rust-lang.org/)
- [Cargo](https://crates.io/)
- [Axum](https://docs.rs/axum/latest/axum/)
- [Docker](https://www.docker.com/)
- [Typst](https://typst.app/#start)
- [JSON](https://www.json.org/json-en.html)

## Folder structure

- `templates/your_appname/`
  - Add `.typ` Typst templates.
  - Template file names are part of API paths.
  - Templates can read JSON with `#let data = json("/data/{app_name}/{template_name}.json")`.
- `data/your_appname/`
  - Add JSON files matching template names for local testing.
- `fonts/`
  - Add `.ttf`, `.otf`, or `.ttc` fonts used by templates.
- `resources/`
  - Add other assets your templates need.

For template examples, see [templates](templates).

## API

Local base URL: `http://localhost:8080`

`<your_appname>` maps to a folder under `templates/`, and `<template>` maps to a `.typ` file in that folder.

Example:

- Template file: `templates/pale-2/pale-2.typ`
- Endpoint path: `/api/v1/genpdf/pale-2/pale-2`

### Endpoint overview

| Endpoint                                    | Method | Request Content-Type                                        | Response Content-Type      | Notes                |
|---------------------------------------------|--------|-------------------------------------------------------------|----------------------------|----------------------|
| `/api/v1/genpdf/{your_appname}/{template}`  | `POST` | `application/json`                                          | `application/pdf`          | Typst + JSON to PDF  |
| `/api/v1/genpdf/html/{your_appname}`        | `POST` | Any (typically `text/html`)                                 | `application/pdf`          | HTML to PDF          |
| `/api/v1/genpdf/image/{your_appname}`       | `POST` | `image/png`, `image/jpeg`, `image/webp`, or `image/svg+xml` | `application/pdf`          | Image to PDF         |
| `/api/v1/genhtml/{your_appname}/{template}` | `POST` | `application/json`                                          | `text/html; charset=utf-8` | Typst + JSON to HTML |
| `/internal/is_alive`                        | `GET`  | -                                                           | -                          | Liveness             |
| `/internal/is_ready`                        | `GET`  | -                                                           | -                          | Readiness            |
| `/internal/metrics`                         | `GET`  | -                                                           | `text/plain`               | Prometheus metrics   |

### Request body size limit

All `POST` endpoints enforce a request body limit of `2097152` bytes (2 MiB), including:

- `POST /api/v1/genpdf/html/{your_appname}`
- `POST /api/v1/genpdf/image/{your_appname}`
- `POST /api/v1/genpdf/{your_appname}/{template}`
- `POST /api/v1/genhtml/{your_appname}/{template}`

Set environment variable `REQUEST_BODY_LIMIT_BYTES` to tune this limit. Example in Dockerfile for 3 MiB:

```dockerfile
FROM ghcr.io/navikt/pdfgenrs:<release>

COPY templates /app/templates
ENV REQUEST_BODY_LIMIT_BYTES=3145728

```

A request body larger than the limit is rejected with `413 Payload Too Large` before the handler runs.

Render request bodies must be read within `REQUEST_BODY_TIMEOUT_SECONDS` (10 seconds
by default). This is a deadline for the entire upload, not a timeout between chunks.
If it expires, the server returns `408 Request Timeout` and releases the admission slot.
Waiting for a compilation permit and rendering have separate timeouts.

### Render request admission

All generation endpoints share an admission limit of twice `MAX_CONCURRENT_COMPILATIONS`
(8 requests by default). If `MAX_CONCURRENT_COMPILATIONS` is `0`, the compilation
limit is disabled but the admission limit stays at 8. Admission slots cover requests
reading their bodies, waiting for a compilation permit, or awaiting a render result.
When all slots are occupied, new render requests receive `503 Service Unavailable`
with `Retry-After` without buffering the body. Health and metrics endpoints are not
subject to this limit.

### Error responses

Application errors returned by generation handlers use
[RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) Problem Details with Content-Type
`application/problem+json`:

```json
{
  "type": "urn:pdfgenrs:error:image-too-large",
  "title": "Payload Too Large",
  "status": 413,
  "detail": "Image '/image.png' has 25001984 pixels, exceeding the maximum of 25000000",
  "trace_id": "…",
  "request_id": "…"
}
```

The `type` member is a stable, machine-readable identifier. Clients should branch on `type` (or the HTTP status), not `detail` text. Known values:

| `type`                                   | Status | Meaning                                              |
|------------------------------------------|--------|------------------------------------------------------|
| `urn:pdfgenrs:error:not-found`           | `404`  | Template or application not found                    |
| `urn:pdfgenrs:error:invalid-request`     | `400`  | Request body is invalid                              |
| `urn:pdfgenrs:error:unsupported-media-type` | `415` | Request Content-Type not supported                 |
| `urn:pdfgenrs:error:method-not-allowed`  | `405`  | HTTP method is not supported for the route           |
| `urn:pdfgenrs:error:payload-too-large`   | `413`  | Request body exceeds the configured size limit       |
| `urn:pdfgenrs:error:invalid-image`       | `400`  | Image is malformed or contradicts its Content-Type   |
| `urn:pdfgenrs:error:image-too-large`     | `413`  | Image exceeds a configured dimension or pixel limit  |
| `urn:pdfgenrs:error:request-body-timeout` | `408`  | Upload exceeded `REQUEST_BODY_TIMEOUT_SECONDS`      |
| `urn:pdfgenrs:error:timeout`             | `408`  | Compilation exceeded `COMPILE_TIMEOUT_SECONDS`       |
| `urn:pdfgenrs:error:overloaded`          | `503`  | Render request admission is full or the compilation permit wait timed out (includes `Retry-After`) |
| `urn:pdfgenrs:error:generation-failed`   | `500`  | Internal rendering error                             |

Request body-limit rejections use Problem Details whether an oversized
`Content-Length` is declared or the limit is exceeded while reading the body.
Axum JSON extractor rejections, method-not-allowed responses, and unknown-path
fallbacks also use Problem Details.

Typst PDF export failures include the full export diagnostic message in `detail`,
These diagnostics may contain document content. Other
generation failures return `Internal server error` unless dev mode is enabled.

`400` and `413` are permanent client errors: retrying the same request will not
succeed. `503` and `408` are transient and may be retried.

### 1) Generate PDF from Typst + JSON

#### `POST /api/v1/genpdf/{your_appname}/{template}`

Compiles a Typst template using JSON request data and returns a PDF.

- Request Content-Type: `application/json`
- Response Content-Type: `application/pdf`
- Success: `200 OK`
- Common errors:
  - `404 Not Found` (template/app not found)
  - `500 Internal Server Error` (rendering failed)

```bash
curl -s -X POST http://localhost:8080/api/v1/genpdf/<your_appname>/<template> \
  -H "Content-Type: application/json" \
  -d '{"key":"value"}' \
  --output output.pdf
```

### 2) Generate PDF from HTML

#### `POST /api/v1/genpdf/html/{your_appname}`

Converts HTML in the request body to a PDF.

- Request Content-Type: any (typically `text/html`)
- Response Content-Type: `application/pdf`
- Success: `200 OK`
- Common errors:
  - `500 Internal Server Error`

```bash
curl -s -X POST http://localhost:8080/api/v1/genpdf/html/<your_appname> \
  -H "Content-Type: text/html" \
  --data-binary '<html><body><h1>Hello</h1></body></html>' \
  --output output.pdf
```

### 3) Generate PDF from image

#### `POST /api/v1/genpdf/image/{your_appname}`

Converts an image to PDF.

The image is centred on the page. Landscape images (width > height) are placed on
a landscape-oriented page. Images larger than the page are scaled down to fit,
preserving their aspect ratio; images smaller than the page keep their natural
size and are never scaled up. Pixels are treated as PostScript points (72 dpi),
so a 595 × 842 px image fills an A4 page exactly.

- Supported Request Content-Type:
  - `image/png`
  - `image/jpeg`
  - `image/webp`
  - `image/svg+xml`
- Response Content-Type: `application/pdf`
- Success: `200 OK`
- Common errors:
  - `400 Bad Request` — the image is malformed (including corrupt image data with a
    valid header) or contradicts the declared Content-Type
    (`type: urn:pdfgenrs:error:invalid-image`)
  - `413 Payload Too Large` — the image exceeds `MAX_IMAGE_DIMENSION_PIXELS` (per side)
    or `MAX_IMAGE_PIXELS` (total), or the body exceeds `REQUEST_BODY_LIMIT_BYTES`
    (`type: urn:pdfgenrs:error:image-too-large`)
  - `415 Unsupported Media Type` — the Content-Type is not a supported image format
  - `500 Internal Server Error` — an internal rendering or export failure occurred

Image dimensions are validated from the header before any pixels are decoded, so an
oversized image is rejected cheaply without consuming compilation capacity. Note that a
small file can still be rejected with `413` if its declared dimensions exceed the limits.
See [Environment variables](#environment-variables) for `MAX_IMAGE_DIMENSION_PIXELS` and
`MAX_IMAGE_PIXELS`.

```bash
curl -s -X POST http://localhost:8080/api/v1/genpdf/image/<your_appname> \
  -H "Content-Type: image/png" \
  --data-binary @image.png \
  --output output.pdf
```

### 4) Generate HTML from Typst + JSON

#### `POST /api/v1/genhtml/{your_appname}/{template}`

Compiles a Typst template using JSON request data and returns HTML.

- Request Content-Type: `application/json`
- Response Content-Type: `text/html; charset=utf-8`
- Success: `200 OK`
- Common errors:
  - `404 Not Found` (template/app not found)
  - `500 Internal Server Error` (rendering failed)

```bash
curl -s -X POST http://localhost:8080/api/v1/genhtml/<your_appname>/<template> \
  -H "Content-Type: application/json" \
  -d '{"key":"value"}'
```

### Dev mode only endpoints (`DEV_MODE=true`)

When `DEV_MODE=true`, valid test data from `data/{your_appname}/{template}.json` is loaded and these GET endpoints are enabled:

- `GET /api/v1/genpdf/{your_appname}/{template}` → returns `application/pdf`
- `GET /api/v1/genhtml/{your_appname}/{template}` → returns `text/html; charset=utf-8`

These endpoints return:

- `200 OK` on success
- `404 Not Found` if template or test data is missing

When `DEV_MODE=false`, these GET endpoints are not available (`405 Method Not Allowed`).

### Health endpoints

#### `GET /internal/is_alive`

- `200 OK` when alive
- `503 Service Unavailable` otherwise

#### `GET /internal/is_ready`

- `200 OK` when ready and at least one template is loaded
- `503 Service Unavailable` otherwise, including when no templates are loaded

### Metrics endpoint

#### `GET /internal/metrics`

Exposes Prometheus metrics for operational monitoring.

- Response Content-Type: `text/plain`
- Success: `200 OK`

Metrics exposed:

| Metric                                          | Type      | Labels                  | Description                                               |
|-------------------------------------------------|-----------|-------------------------|-----------------------------------------------------------|
| `http_requests_total`                           | Counter   | method, path, status    | Total number of HTTP requests                             |
| `http_request_duration_seconds`                 | Histogram | method, path, status    | Request latency distribution                              |
| `http_request_declared_content_length_bytes`    | Histogram | method, path, status    | Request size declared by the Content-Length header; not measured bytes consumed |
| `http_response_declared_content_length_bytes`   | Histogram | method, path, status    | Response size declared by the Content-Length header; not measured bytes sent |
| `typst_compilation_duration_seconds`            | Histogram | output                  | Typst compilation latency distribution                    |
| `template_compilation_duration_seconds`         | Histogram | app_name, template_name | Template compilation request duration distribution         |
| `template_compilations_active`                  | Gauge     | app_name, template_name | Compilation tasks currently executing                     |
| `template_compilation_semaphore_waiting`        | Gauge     | app_name, template_name | Requests waiting to acquire a compilation permit           |
| `template_compilation_semaphore_rejections_total` | Counter | app_name, template_name | Requests rejected after the semaphore acquisition timeout  |
| `template_compilation_timeout_responses_total`  | Counter   | app_name, template_name | Timeout responses returned for compilation requests        |
| `template_compilations_in_flight_after_timeout` | Gauge     | app_name, template_name | Compilation tasks continuing after their request timed out |
| `comemo_evictions_total`                        | Counter   | output                  | Number of comemo cache eviction runs                       |
| `comemo_eviction_threshold`                     | Gauge     | -                       | Configured `COMEMO_EVICTION_THRESHOLD` value               |
| `image_rejections_total`                        | Counter   | reason                  | Images rejected during validation, before compilation      |

The `reason` label on `image_rejections_total` is one of a fixed set:
`undetectable_format`, `format_mismatch`, `unreadable_dimensions`, `zero_dimension`,
`dimension_too_large`, `too_many_pixels`.

#### Runtime and process metrics

Compatible with Nais autoinstrumentation SDK mode.

There is no OpenTelemetry runtime semantic convention for Rust. The process metrics follow
the naming used by the official Prometheus client libraries; the Tokio and saturation
metrics use a local prefix.

The application, `metrics-process` and `metrics-exporter-prometheus` must resolve to one
`metrics` crate version. Separate versions have independent global recorders, so mismatches
silently omit process metrics from `/internal/metrics`.

| Metric | Type | Unit | What it tells you |
|--------|------|------|-------------------|
| `process_cpu_seconds_total` | Counter | seconds | `rate()` over this gives CPU cores in use. Sitting above the CPU request means the pod slows down when the node is busy. |
| `process_resident_memory_bytes` | Gauge | bytes | Actual memory in use. Compare against the memory limit in `nais.yaml` to see how close the pod is to an OOM kill. Typst compilation with large images drives this curve. |
| `process_virtual_memory_bytes` | Gauge | bytes | Reserved address space. Growth here while RSS stays flat is memory mapping, not a leak. |
| `process_virtual_memory_max_bytes` | Gauge | bytes | The address-space rlimit. Context for the previous metric. |
| `process_threads` | Gauge | threads | Tokio worker threads plus blocking threads. Steady growth without a rise in traffic means blocking work is piling up. |
| `process_open_fds` | Gauge | descriptors | Catches leaked files and sockets. Monotonic growth ends in "too many open files". Relevant because templates, fonts and images are read from disk. |
| `process_max_fds` | Gauge | descriptors | The descriptor rlimit. Alert on `process_open_fds / process_max_fds`. |
| `process_start_time_seconds` | Gauge | seconds | Process start as a Unix timestamp. A change without a deploy means the pod crashed or was OOM killed. |
| `tokio_runtime_workers` | Gauge | threads | Worker threads in the runtime. Nearly constant; confirms runtime sizing after a change in pod resources. |
| `tokio_runtime_alive_tasks` | Gauge | tasks | Tasks alive right now. Should rise and fall with traffic. Steady growth means tasks that never finish. |
| `tokio_runtime_global_queue_depth` | Gauge | tasks | Tasks waiting for a free worker. Persistently above zero means latency is added before the work even starts. |
| `pdfgenrs_compile_permits_available` | Gauge | permits | Free compilation slots. Zero over time means requests queue and eventually time out with 503, matching "server is overloaded" in the log. This is the saturation signal. |
| `pdfgenrs_compile_permits_total` | Gauge | permits | The configured `MAX_CONCURRENT_COMPILATIONS`. |
| `pdfgenrs_compile_in_flight` | Gauge | compilations | Compilations running now. Divided by the total, this is saturation as a percentage, which is the number to scale pods on. |

The `pdfgenrs_compile_*` metrics are emitted when `MAX_CONCURRENT_COMPILATIONS` is greater
than `0` (the default is `4`). Setting it to `0` disables the compilation limit and these
metrics are not emitted.
`process_open_fds`, `process_max_fds` and `process_threads` are Linux-only and are absent on
macOS. None of these metrics carry labels, deliberately, to keep cardinality low.

Two things to be aware of on NAIS:

- The prebuilt runtime panels in NAIS APM query language-specific names such as `jvm.*`.
  They will stay empty for a Rust service regardless of what this application exports. Build
  a dashboard on the names above instead.
- NAIS sets CPU requests but not limits, so there is no cgroup quota to divide by. Use
  `rate(process_cpu_seconds_total[5m])`, which gives cores used directly, rather than a
  utilization ratio.

Scraping requires Prometheus to be enabled in `nais.yaml`:

```yaml
spec:
  prometheus:
    enabled: true
    path: /internal/metrics
  observability:
    autoInstrumentation:
      enabled: true
      runtime: sdk
```

`runtime: sdk` is the correct value for a Rust binary. Any other value makes the platform
attempt an agent injection that cannot work.

`pdfgenrs` loads templates into memory on startup and, when `DEV_MODE=true`, also loads valid test-data files. Changes to files in these folders require an application restart.

Font files are loaded from `FONTS_DIR` (default: `fonts`) on startup.

## Applications that use pdfgenrs

- https://github.com/navikt/pdfgenrs-test
- https://github.com/navikt/pengeflyt-pdfgenrs
- https://github.com/navikt/helse-sprinter
- https://github.com/navikt/aap-pdfgenerator
- https://github.com/navikt/aap-pdfgenerator-saksbehandling
- https://github.com/navikt/tiltakspenger-pdfgenrs
- https://github.com/navikt/orkivar-pdfgen
- https://github.com/navikt/mulighetsrommet/tree/main/mulighetsrommet-pdfgenrs
- https://github.com/navikt/pia-pdfgen
- https://github.com/navikt/klage-dittnav-pdfgen
- https://github.com/navikt/medlemskap-oppslag-pdfgen
- https://github.com/navikt/esyfo-pdfgen
- https://github.com/navikt/historisk-superhelt/tree/main/pdfgen
- https://github.com/navikt/pdfprod
- https://github.com/navikt/sp-sprinter

## Environment variables

Configuration can be supplied through command-line options or the corresponding environment
variables. If neither is set, the default value is used.

| Variable                      | Description                                                                                                                                              | Default           |
|-------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------|
| `SERVER_PORT`                 | TCP port the server listens on                                                                                                                           | `8080`            |
| `ROOT_DIR`                    | Root directory used as the Typst filesystem root. Relative `RESOURCES_DIR` and `FONTS_DIR` paths are resolved from this directory.                       | `.`               |
| `TEMPLATES_DIR`               | Directory containing Typst template files                                                                                                                | `templates`       |
| `RESOURCES_DIR`               | Directory containing static resource files (e.g., logos)                                                                                                 | `resources`       |
| `DATA_DIR`                    | Directory containing test JSON data used in dev mode                                                                                                     | `data`            |
| `FONTS_DIR`                   | Directory containing font files used by Typst                                                                                                            | `fonts`           |
| `DEV_MODE`                    | When `true`, enables GET endpoints and loads test data from `DATA_DIR`                                                                                   | `false`           |
| `REQUEST_BODY_LIMIT_BYTES`    | Maximum accepted request body size in bytes                                                                                                              | `2097152` (2 MiB) |
| `REQUEST_BODY_TIMEOUT_SECONDS` | Deadline in seconds for reading a render request body. Must be greater than `0`.                                                                         | `10`              |
| `COMPILE_TIMEOUT_SECONDS`     | Maximum time in seconds to wait for compilation after acquiring a permit. Exceeding this timeout returns `408 Request Timeout`; already-running compilation continues and retains its permit until completion. | `30`              |
| `SHUTDOWN_DRAIN_SECONDS`      | Duration in seconds to wait between marking the application as not ready and not alive during shutdown, allowing Kubernetes to stop routing new traffic. | `5`               |
| `MAX_CONCURRENT_COMPILATIONS` | Maximum number of concurrent compilation tasks allowed. `0` disables the limit.                                                                          | `4`               |
| `SEMAPHORE_ACQUIRE_TIMEOUT_SECONDS` | Maximum time in seconds to wait for a compilation semaphore permit. Exceeded timeout returns `503 Service Unavailable`.                              | `10`              |
| `COMEMO_EVICTION_THRESHOLD`         | Cache-age threshold passed to comemo after Typst PDF, image, or HTML compilation. Entry age increases with each eviction run and resets on a cache hit. Higher values retain entries longer, potentially improving cache hit rate at the cost of memory. Set to `0` to clear the entire cache. | `15`              |
| `MAX_IMAGE_DIMENSION_PIXELS` | Maximum width or height of an uploaded image in pixels. | `8192` |
| `MAX_IMAGE_PIXELS` | Maximum total pixels of an uploaded image. | `25000000` |

### Logging and tracing

`pdfgenrs` uses [`tracing`](https://docs.rs/tracing) with an [`EnvFilter`](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) that reads the standard `RUST_LOG` environment variable to control log verbosity. The default level is `INFO`.

Examples:

```bash
# Show debug logs for pdfgenrs only
RUST_LOG=pdfgenrs=debug

# Show trace logs for all crates
RUST_LOG=trace

# Combine filters
RUST_LOG=pdfgenrs=debug,tower_http=trace
```

See the [`EnvFilter` documentation](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#directives) for the full filter syntax.

#### OpenTelemetry (OTEL) variables

When deployed on [NAIS](https://doc.nais.io/), OpenTelemetry tracing is configured automatically via environment variables injected by the platform. These variables are also respected when running locally if you want to export spans to a collector:

| Variable                          | Description                                                                 | Default      |
|-----------------------------------|-----------------------------------------------------------------------------|--------------|
| `OTEL_EXPORTER_OTLP_ENDPOINT`    | gRPC endpoint for the OTLP span exporter. When unset, no spans are exported. | *(unset)*    |
| `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT` | Timeout for trace export calls in milliseconds.                              | `5000`       |
| `OTEL_EXPORTER_OTLP_TIMEOUT`     | Global OTLP timeout in milliseconds, used when `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT` is not set. | `5000`       |
| `OTEL_SERVICE_NAME`              | Logical service name attached to exported spans                              | `pdfgenrs`   |
| `OTEL_RESOURCE_ATTRIBUTES`       | Additional resource attributes (key=value pairs)                             | *(unset)*    |
| `OTEL_EXPORTER_OTLP_INSECURE`   | Use insecure (plaintext) gRPC connection                                     | *(unset)*    |

These variables affect spans only. Metrics are not exported over OTLP; they are scraped from
`/internal/metrics`. See [Runtime and process metrics](#runtime-and-process-metrics).

`pdfgenrs` resolves OTLP export timeout in this order: `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT`,
then `OTEL_EXPORTER_OTLP_TIMEOUT`, then a `5000ms` fallback when neither variable is set.

## Developing pdfgenrs

### Prerequisites
Install the following tools and verify that they are available:

| Tool | Check installation | Installation guide |
| --- | --- | --- |
| Rust | `bash rustc --version` | [Rust setup](https://rust-lang.org/tools/install/) |
| Cargo | `cargo --version` | [Rust setup](https://rust-lang.org/tools/install/)  |
> [!NOTE]
> Rust minimum version that is required se [Cargo.toml](Cargo.toml#L5)

### Development commands

> [!NOTE]
> Install the dependency audit tool once:
>```bash
>cargo install cargo-audit --locked
>```

`cargo audit` uses `.cargo/audit.toml` to allow unmaintained crates while retaining vulnerability checks and other warnings. The same policy applies in CI.

```bash
cargo audit
cargo fmt -- --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked -- --nocapture
cargo build --locked --release
```

Run the application in dev mode
```bash
export DEV_MODE=true
cargo run 
```

When you are in dev mode you can check out this PDF:
http://localhost:8080/api/v1/genpdf/nav-brev/brev

## Performance tests
see [performance-test/README.md](performance-test/README.md)

## Release

We use standard GitHub Releases.

This project follows [semantic versioning](https://semver.org/) and does **not** prefix tags or release titles with `v` (use `1.2.3`, not `v1.2.3`).

For release steps, see [Creating a release on GitHub](https://docs.github.com/en/repositories/releasing-projects-on-github/managing-releases-in-a-repository#creating-a-release)

## Contact

This project is currently maintained by [@navikt](https://github.com/navikt).

If you have questions, please create an issue and tag it with the appropriate label.

For contact requests within the [@navikt](https://github.com/navikt) org, use the Slack channel `#pdfgenrs`

## Contributing

To get started, fork the repository and create a new branch.

See details in [CONTRIBUTING.md](CONTRIBUTING.md)
