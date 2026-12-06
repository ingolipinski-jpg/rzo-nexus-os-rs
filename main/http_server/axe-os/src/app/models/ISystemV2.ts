export interface ISystemV2Network {
    hostname: string;
    ssid: string;
    macAddr: string;
    ipAddr: string;
    wifiStatus: string;
    wifiRSSI: number;
}

export interface ISystemV2Memory {
    freeHeap: number;
    freeHeapInt: number;
}

export interface INexusHardware {
    processor: string;
    flashBytes: number | null;
    psramBytes: number | null;
    expectedAsics: number;
    detectedAsics: number;
    asicInitialized: boolean;
    tps546IdConfirmed: boolean | null;
    temperatures: (number | null)[];
    fans: { status: string; rpm: number | null }[];
    ethernetDetected: boolean;
    ethernetLink: boolean;
    ethernetHasIp: boolean;
    wifiHasIp: boolean;
}

export interface ISystemV2 {
    deviceModel: string;
    asicModel: string;
    version: string;
    uptimeSeconds: number;
    /** 'running' | 'pausing' | 'paused' | 'resuming' */
    miningState?: string;
    lastResetReason: string;
    network: ISystemV2Network;
    memory: ISystemV2Memory;
    hardware?: INexusHardware;
}
