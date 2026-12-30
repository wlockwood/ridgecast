export const MAX_BYTES = 1_048_576;
const MAX_REQUEST_BYTES = 1_572_864;
export const MAX_NODES = 1_000;
export const MAX_CHANGES = MAX_NODES;
export const EXHAUSTED = 0xffff_ffff;

export const UUID = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";
export const SECRET = /^[0-9a-f]{64}$/;
export const ADMIN_SECRET = /^rcadm_[0-9a-f]{64}$/;
const NETWORK_ID = new RegExp(`^${UUID}$`);
const REQUEST_ID = /^([1-9][0-9]{0,11})-[0-9a-f]{32}$/;

export class ApiError extends Error {
  constructor(readonly status: number, readonly code: string) {
    super(code);
  }
}

type Fields = Record<string, unknown>;
type Node = Fields & { id: number };
export type SerializedNode = { profile: Node; json: string; byteLength: number };
type SerializedChange = { id: number; json: string; nodeBytes: number };

export type Metadata = {
  frequency_mhz: number;
  systems: Record<string, Fields>;
  groups: Record<string, Fields>;
};

const bytes = new TextEncoder();
const WHITESPACE_ONLY = /^\p{White_Space}*$/u;
const EDGE_WHITESPACE = /^\p{White_Space}|\p{White_Space}$/u;

function requireInput(condition: unknown): asserts condition {
  if (!condition) throw new ApiError(400, "invalid_payload");
}

function limit(condition: unknown, code = "payload_too_large"): asserts condition {
  if (!condition) throw new ApiError(413, code);
}

export async function readJson(request: Request) {
  const length = Number(request.headers.get("Content-Length"));
  limit(length <= MAX_REQUEST_BYTES);
  const contentType = request.headers.get("Content-Type")?.split(";")[0].trim().toLowerCase();
  requireInput(contentType === "application/json" && request.body);
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for (;;) {
      const result = await reader.read();
      if (result.done) break;
      total += result.value.byteLength;
      if (total > MAX_REQUEST_BYTES) {
        await reader.cancel();
        throw new ApiError(413, "payload_too_large");
      }
      chunks.push(result.value);
    }
  } finally {
    reader.releaseLock();
  }
  const raw = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    raw.set(chunk, offset);
    offset += chunk.byteLength;
  }
  let text: string;
  let value: unknown;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(raw);
    value = JSON.parse(text);
  } catch {
    throw new ApiError(400, "invalid_json");
  }
  rejectDuplicateKeys(text);
  return { value, raw };
}

// JSON.parse validates syntax, but discards earlier fields with the same
// key. Walk the validated source to detect duplicate keys before using its
// parsed value. Each nested object owns a separate set of decoded names.
function rejectDuplicateKeys(text: string) {
  const containers: (Set<string> | null)[] = [];
  let expectingKey = false;
  for (let index = 0; index < text.length; index += 1) {
    switch (text[index]) {
      case "{":
        requireInput(containers.length < 32);
        containers.push(new Set());
        expectingKey = true;
        break;
      case "[":
        requireInput(containers.length < 32);
        containers.push(null);
        expectingKey = false;
        break;
      case "}":
      case "]":
        containers.pop();
        expectingKey = false;
        break;
      case ",":
        expectingKey = containers.at(-1) instanceof Set;
        break;
      case '"': {
        const start = index;
        let escaped = false;
        index += 1;
        while (text[index] !== '"') {
          if (text[index] === "\\") {
            escaped = true;
            index += 1;
          }
          index += 1;
        }
        if (expectingKey) {
          const key: string = escaped ? JSON.parse(text.slice(start, index + 1)) : text.slice(start + 1, index);
          const siblings = containers.at(-1)!;
          if (siblings.has(key)) throw new ApiError(400, "duplicate_key");
          siblings.add(key);
          expectingKey = false;
        }
        break;
      }
    }
  }
}

function object(value: unknown): Fields {
  requireInput(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}

function checkKeys(fields: Fields, keys: readonly string[]) {
  requireInput(Object.keys(fields).every((key) => keys.includes(key)));
}

function number(value: unknown, min = -Infinity, max = Infinity): number {
  requireInput(typeof value === "number" && Number.isFinite(value) && value >= min && value <= max);
  return value;
}

function integer(value: unknown, min: number, max: number): number {
  const result = number(value, min, max);
  requireInput(Number.isSafeInteger(result));
  return result;
}

function string(value: unknown, max = 256, nonempty = false): string {
  requireInput(typeof value === "string" && value.length <= max && (!nonempty || !WHITESPACE_ONLY.test(value)));
  // JSON strings containing unpaired surrogates are accepted by JavaScript
  // but cannot be decoded as strings by Rust's serde_json.
  requireInput(value.isWellFormed());
  return value;
}

function only(value: unknown, allowed: readonly string[]) {
  requireInput(typeof value === "string" && allowed.includes(value));
}

function boolean(value: unknown) {
  requireInput(typeof value === "boolean");
}

function array(value: unknown): unknown[] {
  requireInput(Array.isArray(value));
  return value;
}

function optional(fields: Fields, key: string, check: (value: unknown) => unknown) {
  if (fields[key] !== undefined) check(fields[key]);
}

function nullable(fields: Fields, key: string, check: (value: unknown) => unknown) {
  if (fields[key] != null) check(fields[key]);
}

const id = (value: unknown) => integer(value, 0, EXHAUSTED);
const revision = (value: unknown) => integer(value, 1, Number.MAX_SAFE_INTEGER);
const positive = (value: unknown) => {
  const result = number(value, 0);
  requireInput(result > 0);
  return result;
};
const nodeTypes = ["Repeater", "User", "Marker"];
const markerIcons = [
  "Pin", "Star", "Flag", "Home", "Work", "Store", "Hospital", "Police", "Fire",
  "School", "Park", "Water", "Mountain", "Camp", "Warning", "Information", "Parking",
  "Airport", "Bus", "Train", "Restaurant", "Coffee", "Gas", "Hotel", "Monument",
  "Museum", "Library", "Bank", "PostOffice", "Tools",
];
const rfNumbers = [
  "tx_power_dbm", "rx_sensitivity_dbm", "antenna_gain_dbi", "antenna_height_agl", "system_loss_db",
];
const sharedRfFields = [
  ...rfNumbers, "repeater", "antenna_pattern", "antenna_vertical_response", "receiver_noise_figure_db",
  "noise_equivalent_bandwidth_hz", "equipment_configuration_id", "antenna_height_reference",
  "antenna_directional", "antenna_azimuth_deg", "antenna_azimuth_target_id", "antenna_front_to_back_db",
];

function color(value: unknown) {
  const components = array(value);
  requireInput(components.length === 4);
  for (const component of components) integer(component, 0, 255);
}

function stringArray(value: unknown) {
  for (const entry of array(value)) string(entry, 256, true);
}

function canonicalGroupText(value: unknown): string {
  const text = string(value, 256, true);
  requireInput(!EDGE_WHITESPACE.test(text));
  return text;
}

// Rust compares UTF-8 strings in codepoint order. Default JavaScript
// ordering compares UTF-16 code units, which can reorder legacy group IDs.
function compareGroupIds(left: string, right: string): number {
  for (let index = 0; index < Math.min(left.length, right.length);) {
    const a = left.codePointAt(index)!;
    const b = right.codePointAt(index)!;
    if (a !== b) return a - b;
    index += a > 0xffff ? 2 : 1;
  }
  return left.length - right.length;
}

function memberships(value: unknown) {
  let previous: string | undefined;
  for (const entry of array(value)) {
    const current = canonicalGroupText(entry);
    requireInput(previous === undefined || compareGroupIds(previous, current) < 0);
    previous = current;
  }
}

function verticalResponse(value: unknown) {
  const fields = object(value);
  checkKeys(fields, ["beamwidth_deg", "maximum_attenuation_db"]);
  requireInput(positive(fields.beamwidth_deg) <= 180);
  number(fields.maximum_attenuation_db, 3);
}

function patternCut(value: unknown, periodic: boolean) {
  const samples = array(value);
  requireInput(samples.length >= (periodic ? 3 : 2) && samples.length <= 4096);
  let previous = -Infinity;
  let peak = -Infinity;
  for (const sample of samples) {
    const fields = object(sample);
    checkKeys(fields, ["angle_deg", "relative_gain_db"]);
    const angle = number(fields.angle_deg, periodic ? 0 : -180, periodic ? 360 : 180);
    requireInput(angle > previous && (!periodic || angle < 360));
    previous = angle;
    peak = Math.max(peak, number(fields.relative_gain_db, -300, 0));
  }
  requireInput(Math.abs(peak) <= 1e-9);
}

function antennaPattern(value: unknown) {
  const fields = object(value);
  checkKeys(fields, ["name", "azimuth", "elevation"]);
  limit(bytes.encode(string(fields.name, 256, true)).byteLength <= 256);
  patternCut(fields.azimuth, true);
  if (fields.elevation !== undefined && array(fields.elevation).length) {
    patternCut(fields.elevation, false);
  }
}

// Mirror the Rust radio types, including displayed octal digits for DCS.
function repeater(value: unknown) {
  const fields = object(value);
  checkKeys(fields, ["output_hz", "input_hz", "access"]);
  integer(fields.output_hz, 1, 100_000_000_000);
  integer(fields.input_hz, 1, 100_000_000_000);
  if (fields.access === undefined || fields.access === "Open") return;
  const code = object(fields.access);
  checkKeys(code, ["Ctcss", "Dcs", "Dmr", "P25"]);
  requireInput(Object.keys(code).length === 1);
  optional(code, "Ctcss", (value) => integer(value, 501, 2999));
  optional(code, "Dcs", (value) => requireInput(/^[0-7]+$/.test(String(integer(value, 0, 777)))));
  optional(code, "Dmr", (value) => integer(value, 0, 15));
  optional(code, "P25", (value) => integer(value, 0, 4095));
}

function lora(value: unknown) {
  const fields = object(value);
  checkKeys(fields, [
    "spreading_factor", "bandwidth_hz", "coding_denominator", "preamble_symbols",
    "payload_bytes", "transmissions_per_hour", "hop_limit", "extra_delay_ms",
  ]);
  integer(fields.spreading_factor, 7, 12);
  requireInput([15625, 31250, 62500, 125000, 250000, 500000].includes(number(fields.bandwidth_hz)));
  integer(fields.coding_denominator, 5, 8);
  integer(fields.preamble_symbols, 6, 65535);
  integer(fields.payload_bytes, 1, 255);
  integer(fields.transmissions_per_hour, 0, 3_600_000);
  integer(fields.hop_limit, 1, 255);
  integer(fields.extra_delay_ms, 0, 3_600_000);
}

function rfFields(fields: Fields, system: boolean) {
  nullable(fields, "repeater", repeater);
  if (system) {
    nullable(fields, "lora", lora);
    nullable(fields, "calibration", (value) => number(value, -60, 60));
  }
  const checkedOptional = system ? optional : nullable;
  for (const key of rfNumbers) {
    if (system) number(fields[key]);
    else nullable(fields, key, number);
  }
  checkedOptional(fields, "antenna_height_reference", (value) => only(value, ["ground", "surface"]));
  checkedOptional(fields, "noise_equivalent_bandwidth_hz", positive);
  checkedOptional(fields, "equipment_configuration_id", string);
  checkedOptional(fields, "antenna_directional", boolean);
  checkedOptional(fields, "antenna_azimuth_deg", number);
  checkedOptional(fields, "antenna_front_to_back_db", number);
  nullable(fields, "receiver_noise_figure_db", number);
  nullable(fields, "antenna_azimuth_target_id", id);
  nullable(fields, "antenna_pattern", antennaPattern);
  nullable(fields, "antenna_vertical_response", verticalResponse);
}

function noiseFloors(value: unknown) {
  for (const entry of array(value)) {
    const fields = object(entry);
    checkKeys(fields, [
      "value_dbm", "center_frequency_hz", "frequency_range_hz", "noise_equivalent_bandwidth_hz",
      "statistic", "measured_at", "duration_seconds", "equipment_configuration_id",
      "broadband_white_noise", "notes",
    ]);
    number(fields.value_dbm);
    positive(fields.noise_equivalent_bandwidth_hz);
    nullable(fields, "center_frequency_hz", positive);
    nullable(fields, "frequency_range_hz", (band) => {
      const range = array(band);
      requireInput(range.length === 2 && positive(range[0]) <= positive(range[1]));
    });
    optional(fields, "statistic", (statistic) => only(statistic, ["median", "p90", "p95", "instantaneous"]));
    optional(fields, "measured_at", (time) => integer(time, 0, Number.MAX_SAFE_INTEGER));
    optional(fields, "duration_seconds", (duration) => number(duration, 0));
    optional(fields, "equipment_configuration_id", string);
    optional(fields, "broadband_white_noise", boolean);
    optional(fields, "notes", (notes) => string(notes, 8192));
  }
}

function node(value: unknown): SerializedNode {
  const fields = object(value);
  checkKeys(fields, [
    ...sharedRfFields, "id", "name", "shortname", "attributes", "lat", "lon", "node_type",
    "marker_icon", "enabled", "hidden", "system_id", "is_backbone", "shared_risk_groups",
    "groups", "noise_floor_mode", "measured_noise_floors", "antenna_elevation_deg",
  ]);
  id(fields.id);
  number(fields.lat, -90, 90);
  number(fields.lon, -180, 180);
  rfFields(fields, false);
  optional(fields, "name", string);
  nullable(fields, "shortname", string);
  nullable(fields, "system_id", (ref) => string(ref, 256, true));
  optional(fields, "node_type", (value) => only(value, nodeTypes));
  nullable(fields, "marker_icon", (value) => only(value, markerIcons));
  for (const key of ["enabled", "hidden", "is_backbone"]) optional(fields, key, boolean);
  optional(fields, "groups", memberships);
  optional(fields, "shared_risk_groups", stringArray);
  optional(fields, "noise_floor_mode", (mode) => only(mode, ["automatic", "modeled_only", "measured_override"]));
  optional(fields, "measured_noise_floors", noiseFloors);
  optional(fields, "antenna_elevation_deg", number);
  optional(fields, "attributes", (attributes) => {
    for (const [key, value] of Object.entries(object(attributes))) {
      string(key, 256, true);
      string(value, 32_768);
    }
  });
  const json = JSON.stringify(fields);
  const byteLength = bytes.encode(json).byteLength;
  limit(byteLength <= 32_768);
  return { profile: fields as Node, json, byteLength };
}

function metadata(fields: Fields): Metadata {
  const frequency_mhz = number(fields.frequency_mhz, 1, 6000);
  const systems = object(fields.systems) as Record<string, Fields>;
  const groups = object(fields.groups) as Record<string, Fields>;
  limit(Object.keys(systems).length <= 256 && Object.keys(groups).length <= 256);
  for (const [key, value] of Object.entries(systems)) {
    const system = object(value);
    checkKeys(system, [...sharedRfFields, "id", "name", "lora", "calibration"]);
    requireInput(string(key, 256, true) === system.id);
    string(system.name);
    rfFields(system, true);
  }
  for (const [key, value] of Object.entries(groups)) {
    const group = object(value);
    checkKeys(group, ["id", "name", "color"]);
    requireInput(canonicalGroupText(key) === group.id);
    canonicalGroupText(group.name);
    nullable(group, "color", color);
  }
  return { frequency_mhz, systems, groups };
}

function requireDistinct(ids: number[]) {
  requireInput(new Set(ids).size === ids.length);
}

export function parsePublish(value: unknown) {
  const input = object(value);
  checkKeys(input, ["title", "data"]);
  const fields = object(input.data);
  checkKeys(fields, ["frequency_mhz", "systems", "groups", "nodes"]);
  const profiles = array(fields.nodes);
  limit(profiles.length <= MAX_NODES, "network_too_large");
  const title = string(input.title, 256, true);
  const meta = metadata(fields);
  const nodes = profiles.map(node);
  const ids = new Set(nodes.map(({ profile }) => profile.id));
  requireInput(ids.size === nodes.length);
  const validTarget = (target: unknown) => target == null || ids.has(target as number);
  const validReference = (profile: Node) =>
    (profile.system_id == null || Object.hasOwn(meta.systems, profile.system_id as string))
    && (profile.groups as string[] | undefined)?.every((group) => Object.hasOwn(meta.groups, group)) !== false
    && validTarget(profile.antenna_azimuth_target_id);
  if (!nodes.every(({ profile }) => validReference(profile))
      || !Object.values(meta.systems).every((system) => validTarget(system.antenna_azimuth_target_id))) {
    throw new ApiError(400, "invalid_reference");
  }
  return { title, meta, nodes };
}

export function parseCreate(value: unknown) {
  const input = object(value);
  checkKeys(input, ["id", "title", "admin_token"]);
  const id = string(input.id, 36);
  const adminToken = string(input.admin_token, 70);
  requireInput(NETWORK_ID.test(id) && ADMIN_SECRET.test(adminToken));
  return { id, title: string(input.title, 256, true), adminToken };
}

// Compose the SQL payload with the serialized node already used for the size
// check. Each surrounding field is a fixed literal or a validated integer.
function change(value: unknown): SerializedChange {
  const fields = object(value);
  switch (fields.kind) {
    case "create": {
      checkKeys(fields, ["kind", "node"]);
      const { profile, json, byteLength } = node(fields.node);
      const { id } = profile;
      return { id, json: `{"kind":"create","id":${id},"node":${json}}`, nodeBytes: byteLength };
    }
    case "update": {
      checkKeys(fields, ["kind", "revision", "node"]);
      const { profile, json, byteLength } = node(fields.node);
      const { id } = profile;
      const expected = revision(fields.revision);
      return { id, json: `{"kind":"update","id":${id},"revision":${expected},"node":${json}}`, nodeBytes: byteLength };
    }
    case "delete": {
      checkKeys(fields, ["kind", "id", "revision"]);
      const target = id(fields.id);
      const expected = revision(fields.revision);
      return { id: target, json: `{"kind":"delete","id":${target},"revision":${expected}}`, nodeBytes: 0 };
    }
    default:
      throw new ApiError(400, "invalid_payload");
  }
}

export function parseSave(value: unknown) {
  const fields = object(value);
  checkKeys(fields, ["epoch", "request_id", "changes", "metadata"]);
  const requestId = string(fields.request_id, 45, true);
  const timestamp = REQUEST_ID.exec(requestId);
  requireInput(timestamp);
  const entries = array(fields.changes);
  limit(entries.length <= MAX_CHANGES);
  const meta = fields.metadata == null ? null : object(fields.metadata);
  if (!meta && !entries.length) throw new ApiError(400, "empty_save");
  if (meta) checkKeys(meta, ["revision", "frequency_mhz", "systems", "groups"]);
  const metadataRevision = meta ? revision(meta.revision) : null;
  const metadataJson = meta ? JSON.stringify(metadata(meta)) : null;
  let contentBytes = metadataJson === null ? 0 : bytes.encode(metadataJson).byteLength;
  limit(contentBytes <= MAX_BYTES, "network_too_large");
  // Every upserted node and supplied metadata must fit in the final graph.
  // Bound their normalized JSON before D1 sees the save. The trigger also
  // counts untouched rows when it checks the complete graph.
  const changes = entries.map((entry) => {
    const serialized = change(entry);
    contentBytes += serialized.nodeBytes;
    limit(contentBytes <= MAX_BYTES, "network_too_large");
    return serialized;
  });
  requireDistinct(changes.map(({ id }) => id));
  return {
    requestId,
    issuedAt: Number(timestamp[1]),
    epoch: string(fields.epoch, 128, true),
    changesJson: `[${changes.map(({ json }) => json).join(",")}]`,
    metadataRevision,
    metadataJson,
  };
}

export function parseInvite(value: unknown) {
  const fields = object(value);
  checkKeys(fields, ["label", "access", "days"]);
  requireInput(fields.access === "view" || fields.access === "edit");
  const label = fields.label === undefined ? "" : string(fields.label, 256);
  return {
    label: WHITESPACE_ONLY.test(label) ? null : label,
    access: fields.access,
    days: integer(fields.days, 1, 365),
  };
}
