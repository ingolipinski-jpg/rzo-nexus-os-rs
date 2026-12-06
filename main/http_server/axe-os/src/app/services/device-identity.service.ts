import { Injectable } from '@angular/core';
import { defer, map, retry, shareReplay, timer } from 'rxjs';
import { SystemService } from './system.service';

// Display identity only. OTP and all security-sensitive requests still use
// the fresh identify endpoint directly. Retry only read requests, while a
// menu/header subscriber exists. Never invent a device model on error.
@Injectable({ providedIn: 'root' })
export class DeviceIdentityService {
  constructor(private system: SystemService) {}

  readonly identity$ = defer(() => this.system.getIdentifyV2()).pipe(
    map(info => {
      if (!info || typeof info.deviceModel !== 'string' || !info.deviceModel.trim()) {
        throw new Error('Invalid device identity');
      }
      return info;
    }),
    retry({ delay: () => timer(5000) }),
    shareReplay({ bufferSize: 1, refCount: true }),
  );
}
