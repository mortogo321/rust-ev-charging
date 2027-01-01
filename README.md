# Rust EV Charging

A management server for electric vehicle charging stations, written in Rust, and the crates it is
built on. Stations connect to it over OCPP 1.6 or 2.0.1. The server decides who may charge, shares
the grid connection of a site between the vehicles, records and prices every session, and offers
all of that through an HTTP API.

| Crate | Purpose | Runs on |
| --- | --- | --- |
| [`csms`](crates/csms) | The charging station management system: OCPP endpoint, HTTP API and webhooks | servers, with PostgreSQL |
| [`ocpp`](crates/ocpp) | OCPP-J framing and typed messages for OCPP 1.6 and 2.0.1 | servers, and microcontrollers with `alloc` |
| [`evse`](crates/evse) | Control pilot, contactor interlock and fault handling of an AC station | microcontrollers: `no_std`, no allocation, no dependencies |
| [`domain`](crates/domain) | Session pricing and load balancing | servers |

`ocpp`, `evse` and `domain` do no I/O. Messages, measurements and times go in, decisions come out,
so the tests can replay any situation without a network or hardware.

## Try it

With Docker, this starts PostgreSQL, creates the schema and an admin, and runs the server:

```shell
export OPERATOR_EMAIL=admin@example.com OPERATOR_PASSWORD=$(openssl rand -hex 16)
docker compose up --build --detach
```

Sign in, add a site with a grid connection of 32 A per phase, and a station. Its key is shown this
once.

```shell
api() { curl --silent --show-error --cookie cookies.txt --cookie-jar cookies.txt --json "$2" "http://localhost:8080/api$1"; }

api /login '{"email": "'$OPERATOR_EMAIL'", "password": "'$OPERATOR_PASSWORD'"}'
site=$(api /sites '{"name": "Garage", "time_zone": "Europe/Berlin", "grid_limit_ma": 32000}' | jq --raw-output .id)
key=$(api /stations '{"site_id": "'$site'", "identity": "CP-1", "max_current_ma": 16000}' | jq --raw-output .key)
```

Now be that station. Any OCPP simulator will do, and so will a WebSocket client:

```shell
npx wscat --connect ws://localhost:9000/ocpp/CP-1 --subprotocol ocpp1.6 --auth "CP-1:$key"
```

```text
> [2,"1","BootNotification",{"chargePointVendor":"Example","chargePointModel":"One"}]
< [3,"1",{"status":"Accepted","currentTime":"2027-01-01T12:00:00.000Z","interval":300}]
> [2,"2","StatusNotification",{"connectorId":1,"errorCode":"NoError","status":"Available"}]
< [3,"2",{}]
< [2,"01a2d16b-676d-750b-8529-63df9ad5d8dd","SetChargingProfile",{"connectorId":1, ...}]
```

The last message comes from the load balancing: a vehicle that plugs in may draw 6 A until it gets
its share. Accept it with `[3,"01a2d16b-...",{"status":"Accepted"}]` and the id that you received.
Until then the server counts 16 A for the station.

The whole API is described at <http://localhost:8080/docs/>, where you can also try it.

## How the server works

```mermaid
flowchart LR
    stations["Charging stations"] -- "OCPP over WebSocket" --> nodes["csms, one or more nodes"]
    operators["Operators and their programs"] -- "HTTP API" --> nodes
    nodes <--> database[("PostgreSQL")]
    nodes -- "Signed webhooks" --> systems["Other systems"]
```

- **PostgreSQL is all that the nodes share.** They are identical, and a station belongs to the one
  that holds its WebSocket. Commands for a station wait in a table, and a notification wakes the
  node that can deliver them. There is no message broker to run.
- **A connection that was replaced cannot write.** A station that reconnects may reach another node
  while its old connection still looks alive. Every connection therefore raises the epoch of its
  station, and whatever a connection stores is stored in a transaction that checks the epoch. A node
  that has not reported for 30 s loses its stations in the same way.
- **Acknowledged means stored.** A station gets its answer after the commit. If the answer is lost,
  the station repeats the message, which changes nothing: a repeated start finds the session, and a
  repeated end finds the bill.
- **Meter values are stored in batches that grow with the load.** They are most of what stations
  send. What arrives while one batch is committed becomes the next, so no reading waits for a timer.
- **What happened is stored with the change itself.** An event, such as the end of a session or an
  edit by an operator, commits in the same transaction, and so do its deliveries to webhooks. The
  deliveries are signed as [Standard Webhooks](https://www.standardwebhooks.com) describes it, and
  failed ones are repeated for more than a day.
- **A webhook cannot reach the internal network.** Its URL has to be HTTPS, and the address that was
  checked is the address that is used. Redirects are not followed.
- **The API denies by default.** A route can only be added together with the role it needs. The same
  value ends up in the check and in the OpenAPI document, and a test walks through all of them.

## Running the server

| Command | |
| --- | --- |
| `csms migrate` | Creates the database schema or brings it up to date |
| `csms create-operator` | Adds an operator, by default an admin, unless the email address is taken |
| `csms serve` | Runs a node |
| `csms openapi` | Prints the OpenAPI document |

### Configuration

Every option is a flag and an environment variable. `csms serve --help` explains them all.

| Variable | Default | |
| --- | --- | --- |
| `DATABASE_URL` | required | PostgreSQL 18 or newer |
| `DATABASE_CONNECTIONS` | `20` | Size of the connection pool of a node |
| `WEBHOOK_KEY` | required | The secrets of webhooks are derived from it. The same 64 hexadecimal digits for every node, from `openssl rand -hex 32` |
| `WEBHOOK_TARGETS` | `public` | `any` also allows HTTP and private addresses, for development |
| `STATION_ADDRESS` | `0.0.0.0:9000` | Where stations connect |
| `STATION_TLS_CERTIFICATE`<br>`STATION_TLS_KEY` | | PEM files with the certificate chain and its key. Without them stations connect unencrypted |
| `STATION_TLS_AUTHORITIES` | | PEM file with the authorities that may issue station certificates |
| `API_ADDRESS` | `127.0.0.1:8080` | Where the API is served. It needs a proxy with TLS in front of it |
| `API_PROXIES` | `0` | How many proxies are in front of it. It has to be exact, or clients could make up their address |
| `ADMIN_ADDRESS` | `127.0.0.1:9090` | Where `/metrics` for Prometheus, `/healthz` and `/readyz` are served |
| `LOG_FORMAT` | `text` | or `json`. `RUST_LOG` sets the level |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | | Where traces are sent, over gRPC |

In the container image the API and the admin listener accept connections from outside the container.

### Connecting stations

A station connects to `/ocpp/` followed by its identity, for example
`wss://csms.example.com:9000/ocpp/CP-1`. The security profiles of OCPP are supported like this:

| Profile | Encryption | How the station proves who it is |
| --- | --- | --- |
| 1 | none | With its key as the password of HTTP basic authentication |
| 2 | TLS | The same |
| 3 | TLS | With a client certificate that has its identity as the common name |

The server only keeps a hash of the key. A station can be set to require a certificate, and its key
is then refused.

### Stopping a node

On `SIGTERM` a node stops being ready, closes the connections of its stations over the course of 5 s
so that they do not all reconnect at the same moment, stores what it has received, and signs off.
The stations continue at another node, and their sessions with them.

## The HTTP API

Operators sign in with an email address and a password, and get a session cookie for 12 hours. Each
role includes the one before it:

| Role | May |
| --- | --- |
| viewer | read sites, stations, sessions with their meter values and bills, tariffs and events, and watch changes live |
| operator | change sites and stations, add tariffs and cards, and send commands to stations: start or stop a session, unlock a connector, restart, read or write a setting, and more |
| admin | manage operators and webhooks, and see what each operator has changed |

Every failure has the same form, [problem details](https://www.rfc-editor.org/rfc/rfc9457), and names
the field that is at fault. Lists are read page by page. `GET /api/live` is a stream of server-sent
events that say which records have changed.

## `ocpp`: messages

Each version has 18 typed actions. Both share Authorize, BootNotification, ChangeAvailability,
DataTransfer, Heartbeat, MeterValues, Reset, SecurityEventNotification, SetChargingProfile,
StatusNotification, TriggerMessage and UnlockConnector. The rest differ:

| | OCPP 1.6 | OCPP 2.0.1 |
| --- | --- | --- |
| Transactions | StartTransaction, StopTransaction, RemoteStartTransaction, RemoteStopTransaction | TransactionEvent, RequestStartTransaction, RequestStopTransaction |
| Settings | GetConfiguration, ChangeConfiguration | GetVariables, SetVariables |
| Monitoring | | NotifyEvent |

An action ties its request to its response, so answering with the wrong type does not compile:

```rust
use ocpp::{Action, CallError, Frame, Version, encode_error, encode_result, v16};

/// Answers one message from a station that speaks OCPP 1.6.
fn answer(text: &str) -> Option<String> {
    let call = match Frame::parse(text) {
        Ok(Frame::Call(call)) => call,
        Ok(_) => return None,
        Err(broken) => return Some(encode_error(Version::V16, &broken.id, &broken.error)),
    };
    let answer = match call.action.as_str() {
        v16::Authorize::NAME => call
            .decode::<v16::Authorize>()
            .map(|request| encode_result::<v16::Authorize>(&call.id, &authorize(&request))),
        unknown => Err(CallError::not_implemented(unknown)),
    };
    Some(answer.unwrap_or_else(|error| encode_error(Version::V16, &call.id, &error)))
}

fn authorize(request: &v16::AuthorizeRequest) -> v16::AuthorizeResponse {
    let status = match request.id_tag.as_str() {
        "04A2B9C1" => v16::AuthorizationStatus::Accepted,
        _ => v16::AuthorizationStatus::Invalid,
    };
    v16::AuthorizeResponse {
        id_tag_info: v16::IdTagInfo {
            expiry_date: None,
            parent_id_tag: None,
            status,
        },
    }
}

assert_eq!(
    answer(r#"[2,"1","Authorize",{"idTag":"04A2B9C1"}]"#).unwrap(),
    r#"[3,"1",{"idTagInfo":{"status":"Accepted"}}]"#
);
assert_eq!(
    answer(r#"[2,"2","Authorize",{}]"#).unwrap(),
    r#"[4,"2","OccurenceConstraintViolation",".: missing field `idTag` at line 1 column 2",{}]"#
);
```

- **Errors say what is wrong.** A refused payload gets the code the specification assigns to a
  missing field, a wrong type or a value out of bounds, and names the field. Each version has its
  own spelling, including the "Occurence" that OCPP 1.6 standardised.
- **Unfamiliar values do not cost readings.** Stations invent measurands and stop reasons. In the
  fields that describe a meter reading or a transaction, such a value is kept as it was sent and
  the message goes through. Where a value decides what happens, an unknown one is refused.
- **Checked against the official schemas.** The tests generate payloads from the JSON schemas of
  the Open Charge Alliance. Every property except `customData` and every enum value has to survive
  a round trip, and every missing field, wrong type and over-long text has to be refused with the
  right code.

The crate does not open connections. Where it reads more or less strictly than the schemas is
listed in [its documentation](crates/ocpp/src/lib.rs).

## `evse`: station safety

`Controller::step` takes one set of measurements and what the network side asks for. It returns
what the control pilot drives and whether the contactor may be closed.

A property test feeds it 2,048 random sequences of pilot levels, sensor failures, requests and
clock jumps. After every step:

- the contactor is closed only for a vehicle in state C, and only while charging is authorized or,
  once the offer is withdrawn, for the less than 6 s the vehicle gets to stop by itself;
- it is open during any fault, and in the same step that residual current or a lost earth shows up;
- once opened, it stays open for at least 5 s;
- the pilot never offers more than the requested limit or the rating of the station.

Residual current, a lost earth and a welded or unresponsive contactor latch until someone clears
them. Overcurrent, a missing vehicle diode and a vehicle that requires ventilation need an unplug.

> [!WARNING]
> This is a demonstration of IEC 61851-1 control logic. It has not been certified and has not run
> on real hardware. Do not use it to switch mains voltage.

## `domain`: pricing and load balancing

**Pricing** is modelled on the tariffs of OCPI 2.2.1. Prices per kWh, per hour of charging, per hour
of parking and per session can depend on the time of day, the date, the weekday, and the energy or
duration of the session. Everything is decimal arithmetic, and amounts are in the minor unit of
the currency. Times are local to the station, including the nights when the clocks change.

**Load balancing** shares one grid connection between stations. Each one in use gets an equal
share, and what a smaller station cannot take goes to the others. A reduction counts only once the
station has confirmed it, and until then no other station gets that current. The tests replay
arbitrary histories of sessions, lost connections, refusals and unanswered messages, and the
stations never draw more than the connection allows.

## Tests

You need [Rust](https://rustup.rs), Git and a PostgreSQL server whose user may create databases. The
OCPP schemas are downloaded rather than redistributed here, so fetch them first:

```shell
docker run --rm --detach --name csms-test --publish 127.0.0.1:5432:5432 --env POSTGRES_HOST_AUTH_METHOD=trust postgres:18-alpine
export DATABASE_URL=postgres://postgres@localhost:5432/postgres SQLX_OFFLINE=true

scripts/fetch-ocpp-schemas.sh
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

The tests of the server run real nodes against a real database, and the stations in them are
WebSocket clients. Every message on those connections is checked against the official schemas. One
test drives three stations through 250 random steps, in which they start and stop sessions, refuse
limits, lose their connection and restart. After each step, none of them may be able to draw more
than the server counts for it.

`ocpp` and `evse` also build for a RISC-V microcontroller without `std`:

```shell
rustup target add riscv32imac-unknown-none-elf
cargo build -p evse -p ocpp --no-default-features --target riscv32imac-unknown-none-elf
```

After a change to an SQL query, `cargo sqlx prepare --workspace` updates the query data in `.sqlx`,
with which the server builds without a database.

## Limits

- The server has been tested against the official schemas, but neither with real stations nor with
  the certification tool of the Open Charge Alliance.
- There is no reservation, no local list of cards, no firmware update and no Plug & Charge.
- A station confirms a lower limit before the vehicle follows it, for which IEC 61851-1 gives the
  vehicle 5 s. The grid connection has to tolerate that.
- A disabled station keeps its share of the grid connection, because nobody knows whether a vehicle
  still charges there.
- A new key has to be entered at the station. The server does not send it over OCPP.
- Bills are calculated, but there are no payments and no invoices.
- There is no web interface apart from the documentation of the API.
- Traces are exported unencrypted, so the collector belongs on the same host or network.

## License

[MIT](LICENSE). OCPP is a protocol of the [Open Charge Alliance](https://openchargealliance.org),
which is not affiliated with this project.
