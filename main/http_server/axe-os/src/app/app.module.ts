import 'chartjs-adapter-moment';

import { LOCALE_ID, NgModule, isDevMode } from '@angular/core';
import { BrowserModule } from '@angular/platform-browser';
import { BrowserAnimationsModule } from '@angular/platform-browser/animations';
import { AppRoutingModule } from './app-routing.module';
import { AppComponent } from './app.component';
import { ThemeModule } from './@theme/theme.module';
import { NbDialogModule, NbMenuModule, NbSidebarModule, NbToastrModule, NbWindowModule } from '@nebular/theme';
import { HTTP_INTERCEPTORS, HttpClient, HttpRequest, provideHttpClient, withInterceptorsFromDi } from '@angular/common/http';
import { TranslateHttpLoader } from '@ngx-translate/http-loader';
import { of, retry, timeout } from 'rxjs';
import en from '../assets/i18n/en.json';
import de from '../assets/i18n/de.json';
import { TranslateLoader, TranslateModule } from '@ngx-translate/core';
import { StoreModule } from '@ngrx/store';
import { ROOT_REDUCERS, metaReducers } from './@reducers';
import { StoreDevtoolsModule } from '@ngrx/store-devtools';
import { StoreRouterConnectingModule } from '@ngrx/router-store';
import { NgbModule } from '@ng-bootstrap/ng-bootstrap';
import { APP_BASE_HREF, HashLocationStrategy, LocationStrategy } from '@angular/common';
import { NB_AUTH_TOKEN_INTERCEPTOR_FILTER, NbTokenStorage } from '@nebular/auth';
import { JWTInterceptor } from './@interceptors/jwt.interceptor';
import { ResponseInterceptor } from './@interceptors/response.interceptor';
import { NbCustomTokenStorage } from './@core/utils.ts/customtokenstorage';
import { CoreModule } from './@core/core.module';
import { I18nModule } from './@i18n/i18n.module';
import { WithCredentialsInterceptor } from './with-credentials.interceptor';
import { OtpSessionInterceptor } from './services/otp-session.interceptor';


export function getAppVersion() {
  // Placeholder gets replaced by Github workflow
  const version = '__VERSION__';

  // return empty string if local build
  return version.includes('VERSION') ? "" : version;
}

export function createTranslateLoader(http: HttpClient) {
  // Placeholder gets replaced by Github workflow
  const commit = '__COMMIT__';

  // detect if it's a local build.
  const isLocal = commit.includes('COMMIT');

  // for local builds don't insert __COMMIT__ into the filename
  const suffix = isLocal ? '.json' : `.${commit}.json`;

  // Core languages travel with the content-hashed JS bundle, not an old
  // separately cached JSON response. Other languages retain the normal loader.
  const remote = new TranslateHttpLoader(http, './assets/i18n/', `${suffix}?rzo=ap11.6`);
  return { getTranslation: (lang: string) => lang === 'en' ? of(en) : lang === 'de' ? of(de) :
    remote.getTranslation(lang).pipe(timeout(8000), retry({ count: 1, delay: 2000 })) };
}

function filterInterceptorRequest(req: HttpRequest<any>): boolean {
  return ['/api/v1/auth/login','/api/v1/auth/refresh-token']
    .some(url => req.url.includes(url));
}

@NgModule({ declarations: [
        AppComponent,
    ],
    bootstrap: [AppComponent], imports: [I18nModule,
        BrowserModule,
        AppRoutingModule,
        BrowserAnimationsModule,
        CoreModule.forRoot(),
        ThemeModule.forRoot(),
        NbMenuModule.forRoot(),
        NbSidebarModule.forRoot(),
        NbDialogModule.forRoot(),
        NbWindowModule.forRoot(),
        NbToastrModule.forRoot(),
        TranslateModule.forRoot({
            defaultLanguage: 'en',
            isolate: false,
            loader: {
                provide: TranslateLoader,
                useFactory: (createTranslateLoader),
                deps: [HttpClient]
            }
        }),
        StoreModule.forRoot(ROOT_REDUCERS, {
            metaReducers,
            runtimeChecks: {
                strictStateImmutability: true,
                strictActionImmutability: true,
                strictStateSerializability: true,
                strictActionSerializability: true
            }
        }),
        StoreDevtoolsModule.instrument({
            name: 'PNET CUSTOM'
        }),
        StoreRouterConnectingModule.forRoot(),
        NgbModule], providers: [
        { provide: LocationStrategy, useClass: HashLocationStrategy },
        // Mock de API SOLO en local (puerto 4200). Inerte en el minero (puerto 80).
        { provide: HTTP_INTERCEPTORS, useClass: JWTInterceptor, multi: true },
        { provide: HTTP_INTERCEPTORS, useClass: ResponseInterceptor, multi: true },
        { provide: HTTP_INTERCEPTORS, useClass: WithCredentialsInterceptor, multi: true },
        { provide: HTTP_INTERCEPTORS, useClass: OtpSessionInterceptor, multi: true },
        { provide: NB_AUTH_TOKEN_INTERCEPTOR_FILTER, useValue: filterInterceptorRequest },
        { provide: APP_BASE_HREF, useValue: "/" },
        { provide: NbTokenStorage, useClass: NbCustomTokenStorage },
        provideHttpClient(withInterceptorsFromDi()),
    ] })
export class AppModule { }
