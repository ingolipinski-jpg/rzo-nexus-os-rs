import { IHistory } from './IHistory';

export interface IDashboardV2System {
    uptime: number;
    shutdown: boolean;
    /** 'running' | 'pausing' | 'paused' | 'resuming' */
    miningState?: string;
    boardError: number;
    overheatTemp: number;
    vrOverheatTemp?: number;   // 0 = no VR shutdown on this board
}

export interface IDashboardV2Performance {
    hashRateTimestamp: number;
    hashRate: number;
    hashRate1m: number;
    hashRate10m: number;
    hashRate1h: number;
    hashRate1d: number;
    bestDiff: number;
    bestSessionDiff: number;
    sharesAccepted: number;
    sharesRejected: number;
    frequency: number;
    asicCount: number;
    smallCoreCount: number;
}

export interface IDashboardV2Power {
    /** Input power and current derived from regulator output measurements. */
    inputEstimated?: boolean;
    watts: number;
    min: number;
    max: number;
    voltage: number;       // V
    voltageMin: number;
    voltageMax: number;
    currentA: number;      // A
    currentAMin: number;
    currentAMax: number;
    coreVoltageActual: number; // V
}

export interface IDashboardV2Fan {
    speed: number;
    rpm: number;
}

export interface IDashboardV2Thermal {
    asicTemp: number;
    vrTemp: number;
    vrTempInt: number;
    asicTemps: number[];
    fans: IDashboardV2Fan[];
}

export interface IDashboardV2Pool {
    active?: boolean;       // pool is currently mining (failover: the selected one)
    host: string;
    port: number;
    user: string;
    connected: boolean;
    activeProtocol: number;
    /** GBT: the node's last block and its age in seconds */
    blockHeight?: number;
    blockAge?: number;
    encrypted: boolean;
    accepted: number;
    rejected: number;
    bestDiff: number;
    pingRtt: number;
    pingLoss: number;
    verifyBlocked?: string;
    poolDifficulty: number;
    networkDifficulty?: number;
    poolDiffErr?: boolean;
}

export interface IDashboardV2Stratum {
    poolMode: number;
    activePoolMode: number;
    usingFallback?: boolean;
    totalBestDiff: number;
    poolBalance?: number;
    pools: IDashboardV2Pool[];
}

export interface IDashboardV2Can {
    hasExtension: boolean;
    enabled: boolean;
}

export interface IDashboardV2BlockHeader {
    pool: number;
    blockHeight: number;
    networkDifficulty: number;
    scriptSig?: string;
    coinbaseValueTotalSatoshis?: number;
    coinbaseValueUserSatoshis?: number;
    verificationOk?: boolean;
    verificationFailCount?: number;
    verificationCheckCount?: number;
}

export interface IDashboardV2CoinbasePool {
    mode: number;
    maxFee: number;
    force: boolean;
}

export interface IDashboardV2Coinbase {
    blockHeaders: IDashboardV2BlockHeader[];
    pools: IDashboardV2CoinbasePool[];
}

/** The last found block (null if none). */
export interface IDashboardV2LastBlock {
    height: number;      // 0 if the pool's coinbase was not decoded
    time: number;        // Unix seconds, 0 without a synced clock
    pool: string | null;
    difficulty: number;
}

export interface IDashboardV2 {
    system: IDashboardV2System;
    performance: IDashboardV2Performance;
    power: IDashboardV2Power;
    thermal: IDashboardV2Thermal;
    stratum: IDashboardV2Stratum;
    can: IDashboardV2Can;
    coinbase: IDashboardV2Coinbase;
    lastBlock?: IDashboardV2LastBlock | null;
    history?: IHistory;
}
