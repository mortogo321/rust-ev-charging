# Rust EV Charging

The core of an electric vehicle charging platform in Rust: the protocol between charging stations
and their management system, the safety logic inside a station, and the rules for pricing sessions
and sharing a grid connection.

| Crate | Purpose | Runs on |
| --- | --- | --- |
| [`ocpp`](crates/ocpp) | OCPP-J framing and typed messages for OCPP 1.6 and 2.0.1 | servers, and microcontrollers with `alloc` |
| [`evse`](crates/evse) | Control pilot, contactor interlock and fault handling of an AC station | microcontrollers: `no_std`, no allocation, no dependencies |
| [`domain`](crates/domain) | Session pricing and load balancing | servers |

None of them does any I/O. Messages, measurements and times go in, decisions come out, so the tests
can replay any situation without a network or hardware.

**Status:** these three crates work and are tested. The system around them comes next and is not in
this repository yet: a management server on PostgreSQL, a station simulator, a web console and
station firmware.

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

## Running the tests

You need [Rust](https://rustup.rs) and Git. The OCPP schemas are downloaded rather than
redistributed here, so fetch them first:

```shell
scripts/fetch-ocpp-schemas.sh
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

Without `--all-features`, Cargo skips the schema tests.

`ocpp` and `evse` also build for a RISC-V microcontroller without `std`:

```shell
rustup target add riscv32imac-unknown-none-elf
cargo build -p evse -p ocpp --no-default-features --target riscv32imac-unknown-none-elf
```

## License

[MIT](LICENSE). OCPP is a protocol of the [Open Charge Alliance](https://openchargealliance.org),
which is not affiliated with this project.
