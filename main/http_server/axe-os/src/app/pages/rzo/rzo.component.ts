import { Component, OnDestroy, OnInit } from '@angular/core';
import { CommonModule } from '@angular/common';
import { HttpClient } from '@angular/common/http';
import { RouterModule } from '@angular/router';
import { NbButtonModule, NbCardModule } from '@nebular/theme';
import { TranslateModule } from '@ngx-translate/core';
import { catchError, exhaustMap, finalize, forkJoin, merge, of, Subject, Subscription, timeout, timer } from 'rxjs';
import { dashboard, hardware, nexus, Panel } from './rzo-view';

@Component({selector:'app-rzo', standalone:true, imports:[CommonModule, RouterModule, NbCardModule, NbButtonModule, TranslateModule], templateUrl:'./rzo.component.html', styleUrls:['./rzo.component.scss']})
export class RzoComponent implements OnInit, OnDestroy {
  panels: Panel[] = [];
  hardwarePanels: Panel[] = [];
  busy = false;
  sampledAt: Date | null = null;
  status = 'RZO.LOADING';
  private readonly manual = new Subject<void>();
  private subscription?: Subscription;
  constructor(private http: HttpClient) {}
  ngOnInit(): void {
    // Only one snapshot in flight. No settings writes or hardware-control calls.
    this.subscription = merge(timer(0, 10000), this.manual).pipe(exhaustMap(() => {
      this.busy = true;
      return forkJoin({
        system: this.http.get<unknown>('/api/v2/system').pipe(timeout(8000), catchError(() => of(null))),
        dashboard: this.http.get<unknown>('/api/v2/dashboard').pipe(timeout(8000), catchError(() => of(null))),
      }).pipe(finalize(() => this.busy = false));
    })).subscribe(({system, dashboard: data}) => {
      this.panels = []; this.hardwarePanels = []; this.sampledAt = null;
      if (!system) { this.status = 'RZO.UNAVAILABLE'; return; }
      if (!nexus(system)) { this.status = 'RZO.UNSUPPORTED'; return; }
      const p = dashboard(data), h = hardware(system);
      this.panels = p || []; this.hardwarePanels = h || [];
      this.sampledAt = p || h ? new Date() : null;
      this.status = p && h ? 'RZO.LIVE' : p || h ? 'RZO.PARTIAL' : 'RZO.UNAVAILABLE';
    });
  }
  refresh(): void { this.manual.next(); }
  ngOnDestroy(): void { this.subscription?.unsubscribe(); this.manual.complete(); }
}
