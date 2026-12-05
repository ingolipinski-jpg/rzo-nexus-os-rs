export interface IAlertSettings {
  webhookUrl: string;
  watchdogEnable: boolean;
  blockFoundEnable: boolean;
  bestDiffEnable: boolean;
  coinbaseVerifyEnable: boolean;
  hardwareFaultEnable?: boolean;
  heartbeatHours?: number;
  showBlockFoundScreen: boolean;
}
