import { dashboard, hardware, nexus, Panel, value } from './rzo-view';

const get = (panels: Panel[] | null, title: string, label: string, index?: number) => panels?.find(p => p.title === 'RZO.' + title && (index === undefined || p.index === index))?.rows.find(r => r.label === 'RZO.' + label)?.value;
const data = () => ({system:{miningState:'running',boardError:0}, performance:{hashRate:10490, sharesAccepted:0, chips:[{hashRate:5046},{hashRate:5444}], bestDiff:123456789012}, power:{inputEstimated:true, coreVoltageActual:2.34, watts:184}, stratum:{poolMode:0,pools:[{active:true,connected:true,activeProtocol:0,accepted:20,pingRtt:1,pingLoss:.125},{active:false,connected:false,activeProtocol:1}]}, lastBlock:null});
const hw = () => ({deviceModel:'NexusS1_2', hardware:{expectedAsics:2, detectedAsics:2, tps546IdConfirmed:null, temperatures:[0,65.19], fans:[{status:'rotating',rpm:4000},{status:'no_tach_pulses',rpm:0}]}});
describe('RZO AP8.4 current API view', () => {
  it('converts GH/s and shows two ASICs without invented sensor mapping', () => {
    const p = dashboard(data()); expect(get(p,'MINING','HASHRATE')).toBe('10.49 TH/s'); expect(get(p,'ASIC','HASHRATE',2)).toBe('5.444 TH/s'); expect(get(p,'ASIC','CHIP_TEMP',1)).toBe('—');
  });
  it('keeps total rail and marks estimated input power', () => {
    const p = dashboard(data()); expect(get(p,'POWER','RAIL_VOLTAGE')).toBe('2.34 V'); expect(get(p,'POWER','INPUT_POWER_EST')).toBe('184 W');
  });
  it('retains valid zero counters, not missing failover counters', () => {
    const p = dashboard(data()); expect(get(p,'MINING','ACCEPTED')).toBe('0'); expect(get(p,'POOL','ACCEPTED',2)).toBe('—'); expect(get(p,'POOL','PROTOCOL',2)).toBe('—');
  });
  it('maps all three active protocols and ping loss fraction', () => {
    const d = data(); [0,1,2].forEach((protocol) => {d.stratum.pools[0].activeProtocol=protocol; expect(get(dashboard(d),'POOL','PROTOCOL',1)).toBe(['RZO.SV1','RZO.SV2','RZO.GBT'][protocol]);});
    expect(get(dashboard(d),'POOL','PING_LOSS',1)).toBe('12.5 %');
    d.stratum.pools[0].pingRtt=0; expect(get(dashboard(d),'POOL','PING_LOSS',1)).toBe('—');
  });
  it('does not invent a block history or a block height', () => {expect(get(dashboard(data()),'LAST_BLOCK','HEIGHT')).toBe('—');});
  it('distinguishes real zero, unknown sensors and missing fan pulses', () => {
    const h = hw(); expect(get(hardware(h),'SENSORS','TMP48')).toBe('0 °C'); expect(get(hardware(h),'FAN','RPM',2)).toBe('0 RPM'); expect(get(hardware(h),'HARDWARE','TPS546')).toBe('—');
  });
  it('rejects unknown API shape and non-Nexus hardware', () => {expect(dashboard(null)).toBeNull(); expect(hardware({deviceModel:'other'})).toBeNull(); expect(hardware({deviceModel:'NexusS1_2'})).toBeNull(); expect(nexus({deviceModel:'NexusS1_2'})).toBeTrue();});
  it('does not round unsafe integer counters or invent measured zero power', () => {expect(value(NaN)).toBe('—'); expect(value(2**64)).toBe('—'); expect(value(null)).toBe('—'); expect(value(0,'W',true)).toBe('—'); expect(value('18446744073709551615')).toBe('18446744073709551615');});
});
