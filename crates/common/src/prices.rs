//! What each metered thing costs, at AWS's list price, for spend protection (C15): the router, the
//! control function and the CLI price usage from this one table.
//!
//! List prices on purpose, never less: free allowances are the whole account's (other workloads
//! use them too), and tiers below list start far above an install's use (egress past 10 TB a
//! month, Lambda past 6 billion GB-s). A budget is checked against what AWS could charge, so it
//! errs high, never low.
//!
//! Prices as read from AWS's price pages in November 2026 (us-east-1 and us-west-1 the same unless
//! a region says otherwise). The dashboard's copy (`web/src/server/costs.ts`) must say the same.

use serde::{Deserialize, Serialize};

/// Billed units, in nano-dollars (10⁻⁹ $) per unit, so a sum of many rows stays exact.
pub type Nanos = i64;

/// A thing that costs money, in the unit AWS bills it by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Meter {
    /// Lambda arm64 duration, in MB-ms of configured memory (start-up included: Lambda bills it).
    FnMbMs,
    /// Lambda x86_64 duration, in MB-ms (the builder's image).
    FnX86MbMs,
    /// Lambda invocations.
    FnRequests,
    /// To visitors, in bytes on the wire (TCP payload and headers): EC2's data transfer out to the
    /// internet plus Global Accelerator's premium, by the visitor's zone (`Zone`); without an
    /// accelerator in front of the routers, the data transfer out alone (`direct_egress`).
    EgressBytes,
    /// From visitors, in bytes on the wire: Global Accelerator bills its premium on whichever
    /// direction carried more each hour, so the ledger charges what this adds over `EgressBytes`.
    /// Without an accelerator it costs nothing.
    IngressBytes,
    /// Between a router and its Lambda workers over the public network, both ways together.
    TunnelBytes,
    /// Out of the router's region to another (the peer cache, cross-region invokes, logs).
    InterRegionBytes,
    /// A function's own calls to the internet, from its environment.
    FnEgressBytes,
    S3Get,
    S3Put,
    /// KMS decrypts (each new environment opens its sealed env vars once).
    KmsDecrypts,
    /// HTTPS requests through the install's CloudFront distribution, by the viewer's zone (the
    /// router's `front.rs`). Bytes between CloudFront and the routers cost nothing on AWS's side,
    /// so such a request's connection isn't priced as `EgressBytes`/`IngressBytes`.
    EdgeRequests,
    /// To viewers through CloudFront, in bytes (the body as sent and an allowance for headers).
    EdgeBytes,
    /// From CloudFront to the routers (requests' headers and bodies), in bytes.
    EdgeOriginBytes,
    /// The distribution's viewer-request function, one run a request.
    EdgeFunctions,
    /// CloudFront's real-time log lines as the router reads them off the install's Kinesis stream
    /// (`edge_stream.rs`): CloudFront's charge for writing a line and Kinesis's for taking it.
    EdgeLogLines,
    /// Queues' requests to SQS (`queue.rs`): each started 64 KB of a request's payload counts as
    /// one, as SQS bills them.
    QueueRequests,
    /// Queues' operations as the app sees them (Vercel's count: each started 4 KiB of a message
    /// sent or delivered, acknowledgements, lease changes): what Usage shows; the cost is in the
    /// other meters.
    QueueOperations,
    /// DynamoDB on demand: write units (1 KB each) and read units (4 KB each), for queues'
    /// idempotency keys and workflows' runs.
    TableWrites,
    TableReads,
    /// EventBridge Scheduler's one-time schedules: messages and runs due later than SQS can hold
    /// them back.
    SchedulerRuns,
    /// Workflows' events as Vercel counts them (`workflow.rs`): what Usage shows; the cost is in
    /// the table's meters.
    WorkflowEvents,
    /// Workflows' bytes written (events, steps, hooks, streams): for Usage too.
    WorkflowBytes,
    /// What a finished run kept in the table, in MB-hours from each item's first write until it
    /// goes (DynamoDB's storage).
    WorkflowStorageMbH,
}

impl Meter {
    pub const ALL: [Meter; 24] = [
        Meter::FnMbMs,
        Meter::FnX86MbMs,
        Meter::FnRequests,
        Meter::EgressBytes,
        Meter::IngressBytes,
        Meter::TunnelBytes,
        Meter::InterRegionBytes,
        Meter::FnEgressBytes,
        Meter::S3Get,
        Meter::S3Put,
        Meter::KmsDecrypts,
        Meter::EdgeRequests,
        Meter::EdgeBytes,
        Meter::EdgeOriginBytes,
        Meter::EdgeFunctions,
        Meter::EdgeLogLines,
        Meter::QueueRequests,
        Meter::QueueOperations,
        Meter::TableWrites,
        Meter::TableReads,
        Meter::SchedulerRuns,
        Meter::WorkflowEvents,
        Meter::WorkflowBytes,
        Meter::WorkflowStorageMbH,
    ];

    /// Its name in the ledger's rows.
    pub fn name(self) -> &'static str {
        match self {
            Meter::FnMbMs => "fn_mb_ms",
            Meter::FnX86MbMs => "fn_x86_mb_ms",
            Meter::FnRequests => "fn_requests",
            Meter::EgressBytes => "egress_bytes",
            Meter::IngressBytes => "ingress_bytes",
            Meter::TunnelBytes => "tunnel_bytes",
            Meter::InterRegionBytes => "inter_region_bytes",
            Meter::FnEgressBytes => "fn_egress_bytes",
            Meter::S3Get => "s3_get",
            Meter::S3Put => "s3_put",
            Meter::KmsDecrypts => "kms_decrypts",
            Meter::EdgeRequests => "edge_requests",
            Meter::EdgeBytes => "edge_bytes",
            Meter::EdgeOriginBytes => "edge_origin_bytes",
            Meter::EdgeFunctions => "edge_functions",
            Meter::EdgeLogLines => "edge_log_lines",
            Meter::QueueRequests => "queue_requests",
            Meter::QueueOperations => "queue_operations",
            Meter::TableWrites => "table_writes",
            Meter::TableReads => "table_reads",
            Meter::SchedulerRuns => "scheduler_runs",
            Meter::WorkflowEvents => "workflow_events",
            Meter::WorkflowBytes => "workflow_bytes",
            Meter::WorkflowStorageMbH => "workflow_storage_mb_h",
        }
    }
}

const GB: f64 = 1_073_741_824.0;
/// $ → nano-dollars.
const NANO: f64 = 1e9;

/// Lambda arm64, per GB-second.
pub const LAMBDA_ARM_GB_S: f64 = 0.000_013_333_4;
/// Lambda x86_64, per GB-second.
pub const LAMBDA_X86_GB_S: f64 = 0.000_016_666_7;
/// Per invocation ($0.20 a million).
pub const LAMBDA_REQUEST: f64 = 0.2 / 1e6;
/// EC2 data transfer out to the internet, per GB (the first 10 TB of a month's tier), in the US,
/// Canada, Mexico and Europe. Elsewhere it's dearer: `egress_gb`.
pub const EGRESS_GB: f64 = 0.09;

/// EC2's (and Lambda's) data transfer out to the internet from `region`, per GB, in the first
/// 10 TB of a month's tier: AWS's price list (AWSDataTransfer, "AWS Outbound" to "External") read
/// 2026-12-24. A region not listed is priced as the dearest of its zone, never less than AWS
/// charges.
pub fn egress_gb(region: &str) -> f64 {
    match region {
        "af-south-1" => 0.154,
        "ap-southeast-3" => 0.132,
        "sa-east-1" | "sa-west-1" => 0.15,
        "ap-northeast-2" => 0.126,
        "ap-east-1" | "ap-southeast-1" => 0.12,
        "me-south-1" => 0.117,
        "ap-northeast-1" | "ap-northeast-3" | "ap-southeast-2" | "ap-southeast-4" | "ap-southeast-6" => 0.114,
        "me-central-1" | "il-central-1" => 0.11,
        "ap-south-1" | "ap-south-2" => 0.1093,
        "ap-east-2" => 0.1083,
        "ap-southeast-5" | "ap-southeast-7" => 0.108,
        r if r.starts_with("us-") || r.starts_with("ca-") || r.starts_with("mx-") || r.starts_with("eu-") => EGRESS_GB,
        r => match Zone::of_region(r) {
            Zone::NA | Zone::EU => EGRESS_GB,
            Zone::AP => 0.132,
            Zone::KR => 0.126,
            Zone::IN => 0.1093,
            Zone::AU => 0.114,
            Zone::SA => 0.15,
            Zone::ME => 0.117,
            Zone::ZA => 0.154,
        },
    }
}
/// Data transfer between a public or Elastic IP and AWS in the same region, per GB each way.
pub const SAME_REGION_PUBLIC_GB: f64 = 0.01;
/// Out of a region in the US, central Canada or Europe to another region, per GB. Elsewhere it's
/// dearer: `inter_region_gb`.
pub const INTER_REGION_GB: f64 = 0.02;

/// Data transfer out of `region` to another region, per GB, as AWS's price list has it for most
/// destinations (AWSDataTransfer, "InterRegion Outbound", read 2026-12-26). What comes in is free.
pub fn inter_region_gb(region: &str) -> f64 {
    match region {
        "af-south-1" => 0.147,
        "sa-east-1" | "sa-west-1" => 0.138,
        "me-south-1" => 0.1105,
        "ap-southeast-3" | "ap-southeast-4" => 0.10,
        "ap-southeast-2" | "ap-southeast-6" => 0.098,
        "ap-east-1" | "ap-northeast-1" | "ap-northeast-3" | "ap-southeast-1" => 0.09,
        "ap-south-1" | "ap-south-2" => 0.086,
        "me-central-1" => 0.085,
        "ap-east-2" | "ap-northeast-2" | "ap-southeast-5" | "ap-southeast-7" | "ca-west-1" | "il-central-1" | "mx-central-1" => 0.08,
        r => match Zone::of_region(r) {
            Zone::NA | Zone::EU => INTER_REGION_GB,
            Zone::AP | Zone::AU | Zone::KR => 0.10,
            Zone::IN => 0.086,
            Zone::ME => 0.1105,
            Zone::SA => 0.138,
            Zone::ZA => 0.147,
        },
    }
}
/// SQS standard queues, per request (64 KB of payload), past the free million a month.
pub const SQS_REQUEST: f64 = 0.40 / 1e6;
/// EventBridge Scheduler, per run, past the free 14 million a month.
pub const SCHEDULER_RUN: f64 = 1.00 / 1e6;
/// KMS, per request.
pub const KMS_REQUEST: f64 = 0.03 / 10_000.0;
/// Lambda's scratch disk past the first 512 MB, per GB-second.
pub const LAMBDA_SCRATCH_GB_S: f64 = 0.000_000_030_9;
/// The builder's images in the registry, a GB kept a month.
pub const ECR_GB_MONTH: f64 = 0.10;
/// DynamoDB on demand: a read unit (4 KB) and a write unit (1 KB), and a GB kept a month, with
/// point-in-time recovery's on top.
pub const DYNAMODB_READ_UNIT: f64 = 0.125 / 1e6;
pub const DYNAMODB_WRITE_UNIT: f64 = 0.625 / 1e6;
pub const DYNAMODB_GB_MONTH: f64 = 0.25;
pub const DYNAMODB_PITR_GB_MONTH: f64 = 0.20;

/// S3 Standard, a GB kept a month, by region.
pub fn s3_gb_month(region: &str) -> f64 {
    match region {
        "us-west-1" => 0.026,
        "ca-central-1" | "ap-south-1" | "ap-southeast-1" | "ap-southeast-2" | "ap-northeast-1" | "ap-northeast-2" | "ap-northeast-3" => 0.025,
        "eu-central-1" => 0.0245,
        "eu-west-2" | "eu-west-3" => 0.024,
        "sa-east-1" => 0.0405,
        _ => 0.023,
    }
}

/// Bytes in a GB, as AWS bills storage and transfer.
pub const GB_BYTES: f64 = GB;

/// S3 standard requests by region: (GET, PUT) per request.
fn s3(region: &str) -> (f64, f64) {
    match region {
        "us-west-1" | "ca-central-1" | "ap-southeast-2" => (0.000_44 / 1000.0, 0.0055 / 1000.0),
        "eu-central-1" => (0.000_43 / 1000.0, 0.0054 / 1000.0),
        "eu-west-2" | "eu-west-3" => (0.000_42 / 1000.0, 0.0053 / 1000.0),
        "ap-northeast-1" | "ap-northeast-3" => (0.000_37 / 1000.0, 0.0047 / 1000.0),
        "ap-northeast-2" => (0.000_35 / 1000.0, 0.0045 / 1000.0),
        "sa-east-1" => (0.000_56 / 1000.0, 0.007 / 1000.0),
        _ => (0.0004 / 1000.0, 0.005 / 1000.0),
    }
}

/// Global Accelerator's zones, as its price table names where traffic came in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Zone {
    NA,
    EU,
    AP,
    IN,
    KR,
    ME,
    SA,
    ZA,
    AU,
}

impl Zone {
    pub const ALL: [Zone; 9] = [Zone::NA, Zone::EU, Zone::AP, Zone::IN, Zone::KR, Zone::ME, Zone::SA, Zone::ZA, Zone::AU];

    pub fn name(self) -> &'static str {
        match self {
            Zone::NA => "NA",
            Zone::EU => "EU",
            Zone::AP => "AP",
            Zone::IN => "IN",
            Zone::KR => "KR",
            Zone::ME => "ME",
            Zone::SA => "SA",
            Zone::ZA => "ZA",
            Zone::AU => "AU",
        }
    }

    pub fn named(name: &str) -> Option<Zone> {
        Zone::ALL.into_iter().find(|z| z.name() == name)
    }

    /// The zone of a router's region (the price table's row).
    pub fn of_region(region: &str) -> Zone {
        match region {
            r if r.starts_with("eu-") => Zone::EU,
            r if r.starts_with("ap-south-") => Zone::IN,
            "ap-northeast-2" => Zone::KR,
            "ap-southeast-2" | "ap-southeast-4" => Zone::AU,
            r if r.starts_with("ap-") => Zone::AP,
            r if r.starts_with("sa-") => Zone::SA,
            r if r.starts_with("me-") || r.starts_with("il-") => Zone::ME,
            r if r.starts_with("af-") => Zone::ZA,
            _ => Zone::NA,
        }
    }

    /// The zone a visitor in `country` (ISO 3166-1 alpha-2) comes in through, by where its nearest
    /// edges are. An estimate the weekly check against the accelerator's own counts corrects; an
    /// unknown country is taken as the dearest zone from the router's (`None`).
    pub fn of_country(country: &str) -> Option<Zone> {
        let c = country.to_ascii_uppercase();
        let c = c.as_str();
        Some(match c {
            "US" | "CA" | "MX" | "GT" | "BZ" | "SV" | "HN" | "NI" | "CR" | "PA" | "CU" | "JM" | "HT" | "DO" | "PR" | "BS" | "TT" | "BB" | "AG" | "DM"
            | "GD" | "KN" | "LC" | "VC" | "AW" | "CW" | "KY" | "BM" | "VI" | "VG" | "TC" | "GL" | "PM" | "SX" | "BQ" | "MF" | "BL" | "AI" | "MS"
            | "GP" | "MQ" => Zone::NA,
            "AR" | "BO" | "BR" | "CL" | "CO" | "EC" | "GY" | "PY" | "PE" | "SR" | "UY" | "VE" | "GF" | "FK" => Zone::SA,
            "AE" | "SA" | "QA" | "BH" | "KW" | "OM" | "IL" | "JO" | "LB" | "IQ" | "IR" | "SY" | "YE" | "PS" | "EG" => Zone::ME,
            "IN" | "BD" | "LK" | "NP" | "PK" | "BT" | "MV" => Zone::IN,
            "KR" => Zone::KR,
            "AU" | "NZ" | "FJ" | "PG" | "NC" | "SB" | "VU" | "WS" | "TO" | "PF" => Zone::AU,
            "JP" | "CN" | "HK" | "MO" | "TW" | "SG" | "MY" | "TH" | "VN" | "PH" | "ID" | "KH" | "LA" | "MM" | "BN" | "TL" | "MN" | "KP" | "KZ" | "UZ"
            | "KG" | "TJ" | "TM" | "AF" | "GU" | "MP" | "PW" | "FM" | "MH" => Zone::AP,
            // Africa south of the Sahara (Johannesburg's and Cape Town's edges).
            "ZA" | "NA" | "BW" | "ZW" | "ZM" | "MZ" | "MW" | "LS" | "SZ" | "MG" | "MU" | "AO" | "KE" | "TZ" | "UG" | "RW" | "BI" | "ET" | "SO" | "DJ"
            | "ER" | "SS" | "SD" | "CD" | "CG" | "GA" | "CM" | "CF" | "TD" | "NG" | "GH" | "CI" | "SN" | "ML" | "BF" | "NE" | "GN" | "SL" | "LR" | "TG"
            | "BJ" | "GM" | "GW" | "CV" | "ST" | "GQ" | "MR" | "KM" | "SC" | "RE" | "YT" => Zone::ZA,
            // Europe, with Russia, Turkey, the Caucasus and North Africa (Europe's edges).
            c if c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()) && EUROPE.contains(&c) => Zone::EU,
            _ => return None,
        })
    }
}

const EUROPE: [&str; 57] = [
    "AD", "AL", "AM", "AT", "AX", "AZ", "BA", "BE", "BG", "BY", "CH", "CY", "CZ", "DE", "DK", "EE", "ES", "FI", "FO", "FR", "GB", "GE", "GG", "GI", "GR",
    "HR", "HU", "IE", "IM", "IS", "IT", "JE", "LI", "LT", "LU", "LV", "MC", "MD", "ME", "MK", "MT", "NL", "NO", "PL", "PT", "RO", "RS", "RU", "SE", "SI",
    "SK", "SM", "TR", "UA", "VA", "XK", "MA",
];

/// Global Accelerator's premium per GB, from routers in `from` to visitors in `to` (Nov 2026).
pub fn accelerator_gb(from: Zone, to: Zone) -> f64 {
    use Zone::*;
    let row: [f64; 9] = match from {
        NA => [0.015, 0.015, 0.035, 0.035, 0.035, 0.035, 0.04, 0.079, 0.105],
        EU => [0.015, 0.015, 0.033, 0.033, 0.035, 0.035, 0.043, 0.067, 0.105],
        AP => [0.012, 0.043, 0.01, 0.032, 0.058, 0.055, 0.049, 0.065, 0.08],
        IN => [0.025, 0.023, 0.023, 0.023, 0.072, 0.074, 0.057, 0.058, 0.094],
        KR => [0.017, 0.02, 0.043, 0.067, 0.043, 0.05, 0.049, 0.06, 0.08],
        ME => [0.032, 0.029, 0.029, 0.029, 0.047, 0.057, 0.061, 0.067, 0.082],
        SA => [0.032, 0.035, 0.041, 0.059, 0.056, 0.057, 0.024, 0.067, 0.083],
        ZA => [0.043, 0.038, 0.045, 0.058, 0.057, 0.067, 0.071, 0.01, 0.091],
        AU => [0.07, 0.07, 0.074, 0.101, 0.091, 0.084, 0.088, 0.093, 0.007],
    };
    row[Zone::ALL.iter().position(|z| *z == to).expect("every zone is in ALL")]
}

/// CloudFront pay-as-you-go by the viewer's zone, as AWS's price list of 2026-10-19 has it (the
/// first 10 TB tier): an HTTPS request, a GB out to viewers, a GB from the edge to the origin.
/// Japan's $0.114 a GB is in `AP` at Asia's $0.120, and Israel in `ME` at $0.110 (Europe's is
/// $0.085): never less than AWS charges.
pub fn cloudfront(zone: Zone) -> (f64, f64, f64) {
    use Zone::*;
    match zone {
        NA => (1.0e-6, 0.085, 0.02),
        EU => (1.2e-6, 0.085, 0.02),
        AP | KR => (1.2e-6, 0.120, 0.06),
        IN => (1.2e-6, 0.109, 0.16),
        ME | ZA => (1.2e-6, 0.110, 0.06),
        SA => (2.2e-6, 0.110, 0.125),
        AU => (1.25e-6, 0.114, 0.08),
    }
}

/// A CloudFront Function's run ($0.10 a million).
pub const CLOUDFRONT_FUNCTION: f64 = 0.1 / 1e6;
/// A real-time log line CloudFront writes ($0.01 a million).
pub const CLOUDFRONT_LOG_LINE: f64 = 0.01 / 1e6;
/// Kinesis Data Streams, provisioned, as us-east-1 prices it: taking a record of up to 25 KB (a
/// log line is a few hundred bytes), and a shard's hour. Reading costs nothing.
pub const KINESIS_PUT_UNIT: f64 = 0.014 / 1e6;
pub const KINESIS_SHARD_HOUR: f64 = 0.015;

/// CloudFront's price for a viewer whose zone isn't known: each part at its dearest.
fn cloudfront_dearest() -> (f64, f64, f64) {
    Zone::ALL.into_iter().map(cloudfront).fold((0.0, 0.0, 0.0), |a, p| (a.0.max(p.0), a.1.max(p.1), a.2.max(p.2)))
}

/// The dearest zone to send to from `from`: what an unknown visitor's bytes are priced at.
pub fn dearest_zone(from: Zone) -> Zone {
    Zone::ALL.into_iter().max_by(|a, b| accelerator_gb(from, *a).total_cmp(&accelerator_gb(from, *b))).expect("zones")
}

/// The price of one unit of `meter` in `region` (the router's, or for Lambda the function's), in
/// dollars. `zone`: the visitor's, for bytes to and from visitors.
pub fn unit_price(meter: Meter, region: &str, zone: Option<Zone>) -> f64 {
    let from = Zone::of_region(region);
    let to = zone.unwrap_or_else(|| dearest_zone(from));
    match meter {
        Meter::FnMbMs => LAMBDA_ARM_GB_S / 1024.0 / 1000.0,
        Meter::FnX86MbMs => LAMBDA_X86_GB_S / 1024.0 / 1000.0,
        Meter::FnRequests => LAMBDA_REQUEST,
        Meter::EgressBytes => (egress_gb(region) + accelerator_gb(from, to)) / GB,
        // Only what's charged over the egress side (see `ingress_extra`).
        Meter::IngressBytes => accelerator_gb(from, to) / GB,
        Meter::TunnelBytes => SAME_REGION_PUBLIC_GB / GB,
        Meter::InterRegionBytes => inter_region_gb(region) / GB,
        Meter::FnEgressBytes => egress_gb(region) / GB,
        Meter::S3Get => s3(region).0,
        Meter::S3Put => s3(region).1,
        Meter::KmsDecrypts => KMS_REQUEST,
        Meter::EdgeRequests => zone.map_or_else(cloudfront_dearest, cloudfront).0,
        Meter::EdgeBytes => zone.map_or_else(cloudfront_dearest, cloudfront).1 / GB,
        Meter::EdgeOriginBytes => zone.map_or_else(cloudfront_dearest, cloudfront).2 / GB,
        Meter::EdgeFunctions => CLOUDFRONT_FUNCTION,
        Meter::EdgeLogLines => CLOUDFRONT_LOG_LINE + KINESIS_PUT_UNIT,
        Meter::QueueRequests => SQS_REQUEST,
        Meter::QueueOperations => 0.0,
        Meter::TableWrites => DYNAMODB_WRITE_UNIT,
        Meter::TableReads => DYNAMODB_READ_UNIT,
        Meter::SchedulerRuns => SCHEDULER_RUN,
        Meter::WorkflowEvents | Meter::WorkflowBytes => 0.0,
        Meter::WorkflowStorageMbH => DYNAMODB_GB_MONTH / 1000.0 / 730.0,
    }
}

/// `quantity` bytes to visitors who reach a router in `region` at its own address, with no
/// accelerator in front: EC2's data transfer out to the internet alone, in nano-dollars, rounded
/// up. (What they send costs nothing.)
pub fn direct_egress(region: &str, quantity: u64) -> Nanos {
    (quantity as f64 * egress_gb(region) / GB * NANO).ceil() as Nanos
}

/// `quantity` of `meter`, in nano-dollars, rounded up.
pub fn cost(meter: Meter, region: &str, zone: Option<Zone>, quantity: u64) -> Nanos {
    (quantity as f64 * unit_price(meter, region, zone) * NANO).ceil() as Nanos
}

/// Bytes on the wire for `payload` bytes of TCP payload one way: each segment's IP and TCP headers
/// (20 + 32 with timestamps) for a segment of at most `MSS` bytes, as the bill counts packets.
pub fn on_wire(payload: u64) -> u64 {
    const MSS: u64 = 1448;
    const HEADERS: u64 = 52;
    payload + payload.div_ceil(MSS) * HEADERS
}

/// The bytes the other way that acknowledge `payload` (a bare ACK of 52 bytes for every two
/// segments, as delayed ACKs go).
pub fn acks_for(payload: u64) -> u64 {
    const MSS: u64 = 1448;
    payload.div_ceil(MSS).div_ceil(2) * 52
}

/// Nano-dollars as dollars.
pub fn dollars(nanos: Nanos) -> f64 {
    nanos as f64 / NANO
}

/// The month a time (unix seconds, UTC) falls in, as `202611`: budgets' months.
pub fn month_of(secs: u64) -> u32 {
    let days = (secs / 86_400) as i64;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year * 100 + month) as u32
}

/// The first second of `month` (`202611`), UTC.
pub fn month_start(month: u32) -> u64 {
    let (y, m) = (i64::from(month / 100), i64::from(month % 100));
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    ((era * 146_097 + doe - 719_468) * 86_400) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months() {
        assert_eq!(month_of(1_795_046_400), 202611); // 2026-11-19
        assert_eq!(month_start(202611), 1_793_491_200); // 2026-11-01
        assert_eq!(month_of(month_start(202612)), 202612);
        assert_eq!(month_of(month_start(202701) - 1), 202612);
        assert_eq!(month_start(202403) - month_start(202402), 29 * 86_400);
    }

    #[test]
    fn prices() {
        // A 1 GB function for an hour: $0.048.
        let hour = cost(Meter::FnMbMs, "us-east-1", None, 1024 * 3_600_000);
        assert!((dollars(hour) - 0.048).abs() < 1e-5, "{}", dollars(hour));
        // A million invocations: $0.20.
        assert!((dollars(cost(Meter::FnRequests, "us-east-1", None, 1_000_000)) - 0.2).abs() < 1e-9);
        // A GB to a visitor in the US from us-east-1: $0.09 + $0.015; to Australia, $0.09 + $0.105.
        let gb = 1u64 << 30;
        assert!((dollars(cost(Meter::EgressBytes, "us-east-1", Some(Zone::NA), gb)) - 0.105).abs() < 1e-9);
        // Out of São Paulo it's $0.15 a GB before any accelerator, and a region AWS opens later is
        // priced as the dearest of its zone.
        assert!((dollars(direct_egress("sa-east-1", gb)) - 0.15).abs() < 1e-9);
        assert!((dollars(cost(Meter::FnEgressBytes, "eu-west-1", None, gb)) - 0.09).abs() < 1e-9);
        assert_eq!(egress_gb("ap-southeast-9"), 0.132);
        assert_eq!(egress_gb("us-west-3"), EGRESS_GB);
        // Between regions: what the sending region charges, and no region at all as the US.
        assert!((dollars(cost(Meter::InterRegionBytes, "us-east-1", None, gb)) - 0.02).abs() < 1e-9);
        assert!((dollars(cost(Meter::InterRegionBytes, "ap-south-1", None, gb)) - 0.086).abs() < 1e-9);
        assert_eq!((inter_region_gb("eu-central-1"), inter_region_gb("sa-east-1"), inter_region_gb("ap-southeast-9"), inter_region_gb("")), (0.02, 0.138, 0.10, 0.02));
        assert!((dollars(cost(Meter::EgressBytes, "us-east-1", Some(Zone::AU), gb)) - 0.195).abs() < 1e-9);
        // Unknown visitors are taken as the dearest.
        assert_eq!(cost(Meter::EgressBytes, "us-west-1", None, gb), cost(Meter::EgressBytes, "us-west-1", Some(Zone::AU), gb));
        // S3 in N. California is dearer.
        assert!(cost(Meter::S3Put, "us-west-1", None, 1000) > cost(Meter::S3Put, "us-east-1", None, 1000));
        assert_eq!(cost(Meter::S3Put, "ap-northeast-2", None, 1000), 4_500_000);
        assert_eq!((s3_gb_month("ap-northeast-2"), s3_gb_month("eu-west-3"), s3_gb_month("eu-north-1")), (0.025, 0.024, 0.023));
        // Through CloudFront: a million HTTPS requests from the US $1.00, from Brazil $2.20; a GB
        // to India $0.109, and India's uploads $0.16 a GB; unknown viewers at each part's dearest.
        assert!((dollars(cost(Meter::EdgeRequests, "us-east-1", Some(Zone::NA), 1_000_000)) - 1.0).abs() < 1e-9);
        assert!((dollars(cost(Meter::EdgeRequests, "us-east-1", Some(Zone::SA), 1_000_000)) - 2.2).abs() < 1e-9);
        assert!((dollars(cost(Meter::EdgeBytes, "us-east-1", Some(Zone::IN), gb)) - 0.109).abs() < 1e-9);
        assert!((dollars(cost(Meter::EdgeOriginBytes, "us-west-1", Some(Zone::IN), gb)) - 0.16).abs() < 1e-9);
        assert_eq!(cost(Meter::EdgeRequests, "us-east-1", None, 1000), cost(Meter::EdgeRequests, "us-east-1", Some(Zone::SA), 1000));
        assert_eq!(cost(Meter::EdgeBytes, "us-east-1", None, gb), cost(Meter::EdgeBytes, "us-east-1", Some(Zone::AP), gb));
        assert_eq!(cost(Meter::EdgeOriginBytes, "us-east-1", None, gb), cost(Meter::EdgeOriginBytes, "us-east-1", Some(Zone::IN), gb));
        assert!((dollars(cost(Meter::EdgeFunctions, "us-east-1", None, 1_000_000)) - 0.1).abs() < 1e-9);
        // A million log lines: CloudFront's cent and Kinesis's 1.4.
        assert!((dollars(cost(Meter::EdgeLogLines, "us-east-1", None, 1_000_000)) - 0.024).abs() < 1e-9);
        for m in Meter::ALL {
            assert_eq!(Meter::ALL.iter().filter(|n| n.name() == m.name()).count(), 1);
        }
        // Rounded up: even one byte costs something.
        assert_eq!(cost(Meter::TunnelBytes, "us-east-1", None, 1), 1);
        assert_eq!(cost(Meter::TunnelBytes, "us-east-1", None, 0), 0);
    }

    #[test]
    fn zones() {
        assert_eq!(Zone::of_country("us"), Some(Zone::NA));
        assert_eq!(Zone::of_country("BD"), Some(Zone::IN));
        assert_eq!(Zone::of_country("DE"), Some(Zone::EU));
        assert_eq!(Zone::of_country("JP"), Some(Zone::AP));
        assert_eq!(Zone::of_country("NG"), Some(Zone::ZA));
        assert_eq!(Zone::of_country("BR"), Some(Zone::SA));
        assert_eq!(Zone::of_country("NZ"), Some(Zone::AU));
        assert_eq!(Zone::of_country(""), None);
        assert_eq!(Zone::of_country("ZZ"), None);
        assert_eq!(Zone::of_region("us-west-1"), Zone::NA);
        assert_eq!(dearest_zone(Zone::NA), Zone::AU);
        for z in Zone::ALL {
            assert_eq!(Zone::named(z.name()), Some(z));
        }
    }

    #[test]
    fn wire() {
        assert_eq!(on_wire(0), 0);
        assert_eq!(on_wire(1), 53);
        assert_eq!(on_wire(1448), 1500);
        assert_eq!(on_wire(1449), 1553);
        assert_eq!(acks_for(1448 * 4), 104);
    }
}
