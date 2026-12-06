// AP8.4: AP4 card/row presentation, bound only to the current Rust API.
export type Obj = Record<string, unknown>;
export type Row = { label: string; value: string; translateValue?: boolean };
export type Panel = { title: string; rows: Row[]; index?: number };
export const obj = (x: unknown): Obj => x !== null && typeof x === 'object' && !Array.isArray(x) ? x as Obj : {};
const array = (x: unknown): unknown[] => Array.isArray(x) ? x : [];
export const nexus = (x: unknown): boolean => obj(x)['deviceModel'] === 'NexusS1_2';
export function value(x: unknown, unit = '', positive = false): string {
  if (typeof x === 'string' && x.length) return x;
  if (typeof x === 'number' && Number.isFinite(x) && (!Number.isInteger(x) || Number.isSafeInteger(x)) && (!positive || x > 0)) {
    return `${Number.isInteger(x) ? x : Number(x.toFixed(3))}${unit ? ' ' + unit : ''}`;
  }
  return '—';
}
const row = (label: string, x: unknown, unit = '', positive = false): Row => ({label: 'RZO.' + label, value: value(x, unit, positive)});
const state = (label: string, x: unknown): Row => ({label: 'RZO.' + label, value: typeof x === 'boolean' ? (x ? 'RZO.YES' : 'RZO.NO') : '—', translateValue: typeof x === 'boolean'});
const keyed = (label: string, x: unknown, map: Record<string, string>): Row => {
  const key = (typeof x === 'string' || typeof x === 'number') && Object.prototype.hasOwnProperty.call(map, String(x)) ? map[String(x)] : undefined;
  return {label: 'RZO.' + label, value: key ? 'RZO.' + key : '—', translateValue: !!key};
};
const panel = (title: string, rows: Row[], index?: number): Panel => ({title: 'RZO.' + title, rows, index});
function rate(label: string, x: unknown): Row {
  return typeof x === 'number' && x >= 1000 ? row(label, x / 1000, 'TH/s') : row(label, x, 'GH/s');
}
function sensor(label: string, x: unknown): Row { return row(label, x, '°C'); }
function powerRows(p: Obj): Row[] {
  const estimated = p['inputEstimated'] === true;
  return [row('INPUT_VOLTAGE', p['voltage'], 'V', true), row('RAIL_VOLTAGE', p['coreVoltageActual'], 'V', true),
    row(estimated ? 'INPUT_CURRENT_EST' : 'INPUT_CURRENT', p['currentA'], 'A', true), row(estimated ? 'INPUT_POWER_EST' : 'INPUT_POWER', p['watts'], 'W', true)];
}
export function dashboard(raw: unknown): Panel[] | null {
  const d = obj(raw), sys = obj(d['system']), perf = obj(d['performance']), p = obj(d['power']), therm = obj(d['thermal']), stratum = obj(d['stratum']);
  if (!Object.keys(sys).length || !Object.keys(perf).length || !Object.keys(stratum).length) return null;
  const out: Panel[] = [panel('MINING', [keyed('MINING_STATE', sys['miningState'], {running:'RUNNING', pausing:'PAUSING', paused:'PAUSED', resuming:'RESUMING'}),
    row('BOARD_ERROR', sys['boardError']), rate('HASHRATE', perf['hashRate']), rate('HASHRATE_1M', perf['hashRate1m']), rate('HASHRATE_10M', perf['hashRate10m']), rate('HASHRATE_1H', perf['hashRate1h']), rate('HASHRATE_1D', perf['hashRate1d']),
    row('ACCEPTED', perf['sharesAccepted']), row('REJECTED', perf['sharesRejected']), row('BEST_DIFF', perf['bestDiff']), row('BEST_SESSION', perf['bestSessionDiff']), row('FREQUENCY_REPORTED', perf['frequency'], 'MHz', true)]),
    panel('POWER', powerRows(p)), panel('POOL_MODE', [keyed('MODE', stratum['poolMode'], {0:'FAILOVER', 1:'DUAL'}), state('FALLBACK', stratum['usingFallback']), row('POOL_BALANCE', stratum['poolBalance'], '%')])];
  const chips = array(perf['chips']);
  for (let i=0; i<2; i++) {
    const chip = obj(chips[i]);
    out.push(panel('ASIC', [row('MODEL', 'BM1373'), rate('HASHRATE', chip['hashRate']), rate('ERROR_HASHRATE', chip['errorHashRate']), row('CHIP_TEMP', null)], i+1));
  }
  array(stratum['pools']).slice(0, 2).forEach((rawPool, i) => {
    const pool = obj(rawPool), connected = pool['connected'] === true;
    const ping = pool['pingRtt'], loss = pool['pingLoss'];
    const hasPing = connected && typeof ping === 'number' && Number.isFinite(ping) && ping > 0;
    out.push(panel('POOL', [row('HOST', pool['host']), row('PORT', pool['port'], '', true), state('CONNECTED', pool['connected']), state('ACTIVE', pool['active']),
      keyed('PROTOCOL', connected ? pool['activeProtocol'] : null, {0:'SV1', 1:'SV2', 2:'GBT'}), state('ENCRYPTED', connected ? pool['encrypted'] : null),
      row('ACCEPTED', pool['accepted']), row('REJECTED', pool['rejected']), row('BEST_DIFF', pool['bestDiff']), row('POOL_DIFFICULTY', pool['poolDifficulty'], '', true), row('NETWORK_DIFFICULTY', pool['networkDifficulty'], '', true),
      row('PING', hasPing ? ping : null, 'ms', true), row('PING_LOSS', hasPing && typeof loss === 'number' && loss >= 0 && loss <= 1 ? loss * 100 : null, '%'), row('VERIFY_REASON', pool['verifyBlocked'])], i+1));
  });
  const reportedFans = array(therm['fans']);
  out.push(panel('COOLING', [row('FAN_1_DUTY', obj(reportedFans[0])['speed'], '%'), row('FAN_2_DUTY', obj(reportedFans[1])['speed'], '%')]));
  const last = obj(d['lastBlock']);
  const unix = last['time'];
  out.push(panel('LAST_BLOCK', [row('HEIGHT', last['height'], '', true), row('POOL', last['pool']), row('DIFFICULTY', last['difficulty'], '', true),
    row('TIME', typeof unix === 'number' && Number.isFinite(unix) && unix > 0 && unix < 8640000000000 ? new Date(unix * 1000).toISOString() : null)]));
  return out;
}
export function hardware(raw: unknown): Panel[] | null {
  if (!nexus(raw)) return null;
  const s = obj(raw), h = obj(s['hardware']);
  if (!Object.keys(h).length) return null;
  const temps = array(h['temperatures']), fans = array(h['fans']);
  const out = [panel('HARDWARE', [row('MODEL', s['deviceModel']), row('FIRMWARE', s['version']), row('PROCESSOR', h['processor']),
    row('FLASH', h['flashBytes'], 'B', true), row('PSRAM', h['psramBytes'], 'B', true), row('EXPECTED_ASICS', h['expectedAsics']), row('DETECTED_ASICS', h['detectedAsics']), state('ASIC_INITIALIZED', h['asicInitialized']), state('TPS546', h['tps546IdConfirmed'])]),
    panel('SENSORS', [sensor('TMP48', temps[0]), sensor('TMP49', temps[1])]),
    panel('NETWORK', [state('ETH_DETECTED', h['ethernetDetected']), state('ETH_LINK', h['ethernetLink']), state('ETH_IP', h['ethernetHasIp']), state('WIFI_IP', h['wifiHasIp'])])];
  for(let i=0;i<2;i++) {
    const fan = obj(fans[i]), status = fan['status'];
    out.push(panel('FAN', [keyed('STATUS', status, {rotating:'ROTATING', no_tach_pulses:'NO_TACH', invalid_reading:'INVALID', unreadable:'UNREADABLE'}), row('RPM', status === 'rotating' || status === 'no_tach_pulses' ? fan['rpm'] : null, 'RPM')], i+1));
  }
  return out;
}
