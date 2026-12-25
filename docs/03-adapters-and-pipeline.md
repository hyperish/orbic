# 03. 파이프라인과 호환 어댑터 (orbic)

> 코어와 어댑터의 분리, HTTP 오리진 및 파일 저장의 책임 범위는 **확정**입니다. 기존 도메인별 제안은 해당 절에 표시합니다. 기준일 2026-11-26

`orbic`의 모든 백엔드 도메인(DB, Cache, MSA, WS/WT)은 **내부 고성능 코어 파이프라인**과 **외부·인프라 호환 어댑터**의 2단 구조로 동작합니다(`hyperish/docs` `02-core-contracts.md` §2~§7).

## 1. 백엔드 요청·작업 파이프라인

이 파이프라인은 `orbic-core`가 소유하며, 외부 어댑터·내부 MSA 채널·인메모리 `TestClient`가 모두 같은 진입점을 호출합니다. 어댑터와 `TestClient`는 아래 단계를 복제하지 않습니다(`hyperish/docs` `02-core-contracts.md` §5).

1. **어댑터 수신 및 컨텍스트 생성**: 외부 어댑터(`orbic-adapter-http`, `orbic-adapter-ws` 등) 또는 내부 MSA 채널이 요청을 받아 상관관계 ID(`requestId`)와 구조적 취소 토큰(`CancellationToken`)을 포함한 요청 컨텍스트(핸들러에는 `Ctx<T>`로 주입)를 생성합니다.
2. **접근 권한·멱등성 게이트**:
   - 보호 대상은 요청 시점마다 소유 계층이 권한과 철회 여부를 검사합니다(`02-core-contracts.md` §6).
   - 부수효과가 있는 생성성 요청(`POST`로 바인딩한 라우트)의 `Idempotency-Key`는 `orbic-cache`를 통해 중복 실행과 동시 처리(`409 request_in_progress`)를 제어합니다. 게이트는 키가 온 요청에만 작동하고, 키가 없으면 그대로 처리합니다. 처음 응답은 성공이든 `Domain` 오류든 그대로 재사용하고, `Infra`·`Internal` 오류는 저장하지 않아 다시 시도할 수 있습니다. "같은 본문"은 레일(미디어 타입)과 본문 바이트의 다이제스트가 모두 같은 것이며, 같은 키를 다른 레일로 보내면 `409 idempotency_key_mismatch`입니다. 보관 기간은 구현이 정하고 문서화합니다.
   - **게이트 세부 (제안, 2026-11-24)**: 처음 응답의 보관 기간은 24시간입니다. 처리 중 응답의 `Retry-After`는 1초입니다. 키는 1~255바이트의 출력 가능한 문자열이며 어기면 `400 invalid_request`입니다. 바인딩된 메서드로 판정하므로 고속 레일로 `POST`가 되어 오는 `GET` 바인딩 `#[server]` 함수는 게이트를 거치지 않습니다. 키 범위의 경로는 패턴이 아니라 실제 경로입니다. 인증 주체(가드가 요청 스코프에 넣는 `Principal`)가 없는 요청은 응답의 주인을 한정할 수 없으므로 저장도 재사용도 하지 않습니다. 인프로세스 레일은 본문 바이트와 전송 재시도가 없어 게이트를 거치지 않습니다. 실패(`Infra`·`Internal`)했거나 도중에 취소된 요청은 키를 즉시 풀어 다시 시도할 수 있습니다.
   - 순서는 라우트 매칭(고속 레일이면 함수 식별자와 스키마 지문 판정 포함) → `wrap` 가드(선언한 순서대로) → 멱등성 게이트 → 추출·검증 → 핸들러입니다. 멱등 응답 재사용은 항상 인증·권한 검사 뒤이고, 키의 범위는 인증 주체·메서드·경로·키의 조합입니다(`hyperish/docs` `02-core-contracts.md` §6).
   - **응답 저장 실패 (확정, 2026-11-30)**: 핸들러가 끝난 뒤 그 응답을 멱등 저장소에 남기지 못하면(공유 캐시 장애 등) 요청은 저장 오류로 끝나고, 키는 보존 기간(24시간) 동안 처리 중으로 남습니다. 그동안 같은 키로 다시 보내면 `request_in_progress`를 받습니다. 결과를 알 수 없는 외부 효과를 다시 실행하지 않기 위한 동작이며, 보존 기간이 지나면 핸들러가 다시 실행됩니다. 결과가 확정되지 않은 일은 클라이언트가 조회로 확인합니다.
   - `RateLimit`는 선언한 창(`per_minute(60)`이면 1분)이 지나면 초기화되며, 남은 횟수와 초기화까지 남은 시간을 `hyperish/docs` `03-api-protocol.md` §8의 헤더로 `RateLimit` 가드에 도달한 요청의 응답에 싣습니다. 앞선 가드가 먼저 거부한 요청은 세지 않고 헤더도 없습니다. 프록시 뒤에서 클라이언트 주소는 신뢰하도록 지정한 프록시가 전달한 값을 씁니다. 키와 범위는 `01-dx-and-dsl.md` §1의 조립 계약이 정합니다. (제안, 2026-11-24) 창은 주체의 첫 요청에서 시작하는 고정 창이고, 초과하면 `429 rate_limited`와 창이 끝날 때까지의 `Retry-After`(초 단위 올림)입니다. `RateLimit`이 겹치면 응답 헤더는 남은 횟수가 가장 적은 것을 싣습니다. 프록시도 주소도 없는 요청(인프로세스)은 하나의 익명 주체로 셉니다.
   - `orbic-core`는 멱등 키, 속도 제한 정보, 자격 증명을 전송 중립 요청·응답 메타데이터로 다룹니다. 이를 HTTP 헤더(`Idempotency-Key`, `RateLimit-*`, 쿠키, `Authorization`, `X-CSRF-Token`)와 맞바꾸는 것은 `orbic-adapter-http`입니다.
3. **도메인 실행 및 커밋/보상**:
   - `orbic-db` 트랜잭션과 `orbic-jobs` 워커는 취소 가능 지점과 커밋 지점을 명시하며, 커밋 이후 실패 시 보상 절차 또는 재조정(reconciliation) 상태를 기록합니다(`02-core-contracts.md` §3).
4. **응답 변환**: 내부 구조화 오류(`Domain` / `Infra` / `Internal`)는 어댑터 경계에서 내부 스택 노출 없이 외부 규약의 오류 형식으로 변환됩니다. `#[server]` 스텁이 두 레일에서 같은 오류를 복원할 수 있도록, HTTP 변환은 오류의 종류와 재시도 가능 여부를 상태 코드와 `Retry-After`로 왕복 가능하게 정의합니다(`Domain`은 4xx, `Infra`는 `503`, `Internal`은 `500` — `hyperish/docs` `03-api-protocol.md` §4, `01-dx-and-dsl.md` §2).
   - `Domain`: `code`가 `03-api-protocol.md` §4 표에 있으면 그 상태 코드, `_not_found`로 끝나면 `404`, 그 밖은 `422`입니다. `code`는 그대로 내보냅니다.
   - `Infra`: `503`입니다. `code`는 오류가 공개용으로 선언한 값이면 그대로, 아니면 `service_unavailable`입니다. 재시도 가능하면 `Retry-After`를 붙입니다.
   - `Internal`: `500 internal_error`입니다. 원문은 로그에만 남깁니다.
   - 프레임워크가 내는 오류: 라우트 없음 `404 route_not_found`, 메서드 불일치 `405 method_not_allowed`, 본문 크기 초과 `413 payload_too_large`, 받을 수 없는 본문 형식 `415 unsupported_media_type`(고속 레일을 받지 않는 경로, 모르는 함수 식별자 포함), 고속 레일 스키마 불일치 `415 schema_mismatch`, CSRF 실패 `403 csrf_token_invalid`.
   - 위 규칙으로 정한 공개 형태(종류, `code`, `message`, `details`, 재시도 가능 여부, `requestId`)는 레일을 고르기 전에 한 번만 만듭니다. 표준 레일은 그것을 봉투와 상태 코드로, 고속 레일은 같은 상태 코드에 그것을 아카이브해 싣습니다(`hyve/docs/03-adapters-and-pipeline.md` §3.3). `Infra`의 `code` 치환과 `Internal`의 가림은 두 레일에 똑같이 적용되고, 내부 오류 값 자체는 어느 레일로도 나가지 않습니다.

- **`TestClient`의 위치**: `TestClient`는 소켓만 빼고 `orbic-adapter-http`의 변환 계층(상태 코드, 헤더, 봉투, CORS, 보안 헤더, 요청 크기 제한)을 그대로 통과합니다. 그래서 같은 시나리오가 `TestClient`와 실제 서버에서 같은 응답을 냅니다. `TestClient`는 `hyve-api`의 전송 트레이트도 구현하며, 레일을 지정하면 `#[server]` 스텁의 호출을 그 레일의 직렬화와 변환 계층까지 통과시킵니다. 레일을 지정하지 않은 인프로세스 전송은 직렬화 없이 파이프라인만 거칩니다(`hyve/docs/03-adapters-and-pipeline.md` §3.2).
- **HTTP 변환 세부 (제안, 2026-11-24)**: `orbic-adapter-http`의 `HttpApp::handle`이 소켓 없는 변환 전체이고 `HttpApp::serve`는 소켓만 더합니다. `TestClient`는 `handle`을 부릅니다.
  - 설정: 앱 루트에 `provide`한 `HttpConfig`(없으면 기본값)를 서버와 `TestClient`가 함께 읽습니다. 본문 상한 1 MiB, CORS 허용 Origin(정확한 Origin만, `*`는 조립 실패), 신뢰하는 프록시 주소 범위, `/metrics` 허용 범위(기본 루프백), 세션 쿠키 이름(기본 `hyperish_session`), 셧다운 유예 30초.
  - 상관관계 ID: 요청 헤더 `X-Request-Id`가 1~128자의 출력 가능한 ASCII면 그 값을, 아니면 새 값을 씁니다(거부하지 않음). 모든 응답이 같은 헤더로 그 ID를 싣습니다(`hyperish/docs` `03-api-protocol.md` §4).
  - 레일: `Content-Type`이 `application/vnd.hyperish.rkyv`면 고속 레일이고 `Hyperish-Fn`과 16진수 `Hyperish-Schema`가 없으면 `415 unsupported_media_type`입니다. 본문이 있는 표준 레일 요청은 `application/json`(매개변수 허용)이어야 합니다. 고속 레일의 오류는 아카이브한 오류 값이지만 `415`는 폴백 신호라 JSON 봉투입니다. 어댑터가 파이프라인 전에 내는 오류(`413`, `415`, API 메서드가 아닌 메서드의 `405`, HTTPS 거부, 허용하지 않은 Origin의 사전 요청)는 JSON 봉투입니다.
  - 재시도: 오류가 재시도 가능할 때만, 그리고 그때는 반드시 `Retry-After`를 붙입니다. 값은 파이프라인이 정한 초(속도 제한의 초기화까지, 처리 중 응답의 1초) 또는 기본 1초입니다. `rate_limited`와 `request_in_progress`는 재시도 가능한 오류입니다. `405`는 `Allow`를 붙입니다.
  - 자격 증명: `Authorization: Bearer`가 쿠키보다 우선합니다(헤더는 의도해서 보내고 쿠키는 저절로 실림). 세션 쿠키는 `Path=/; HttpOnly; Secure; SameSite=Lax`이고 `Max-Age`가 없는 세션 쿠키입니다(만료는 서버의 유휴·무조건 만료가 정함). 로그아웃은 `Max-Age=0`으로 지웁니다.
  - 보안 헤더(모든 응답): `Content-Security-Policy: default-src 'none'; frame-ancestors 'none'`, `Strict-Transport-Security: max-age=31536000`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store`. 앱 핸들러는 응답 헤더를 정하지 않습니다. `orbic-adapter-serge`가 만드는 페이지·에셋 응답만 자기 `Content-Security-Policy`와 `Cache-Control`로 기본값을 대신하고, `Strict-Transport-Security`·`X-Content-Type-Options`·`Referrer-Policy`는 모든 응답에서 위 값으로 고정합니다(확정, 2026-11-30).
  - CORS: 허용한 Origin의 요청에 `Access-Control-Allow-Origin`(그 Origin), `Access-Control-Allow-Credentials: true`, `Access-Control-Expose-Headers`(`Retry-After`, `RateLimit-*`, `X-Request-Id` — 다른 Origin의 스텁이 재시도 가능 여부를 복원하려면 필요)를 붙이고, 모든 응답에 `Vary: Origin`을 붙입니다. 사전 요청(`OPTIONS` + `Origin` + `Access-Control-Request-Method`)은 파이프라인 전에 답하며, 허용한 Origin이면 `204`와 허용 메서드·헤더·`Access-Control-Max-Age: 600`, 아니면 `403 forbidden`입니다.
  - 프록시: 신뢰하는 프록시가 직접 보낸 요청만 `X-Forwarded-For`·`X-Forwarded-Proto`를 믿습니다. 클라이언트 주소는 `X-Forwarded-For`에서 오른쪽부터 신뢰하는 프록시가 아닌 첫 항목이고(왼쪽 항목은 클라이언트가 쓴 값), 형식이 깨진 사슬은 믿지 않습니다. 스킴은 `X-Forwarded-Proto`의 마지막 값(가장 가까운 프록시가 본 값)입니다.
  - 취소: 요청은 자기 연결의 작업 안에서 실행되어, 클라이언트가 연결을 끊으면 핸들러가 취소됩니다. 셧다운은 수신을 멈추고 파이프라인의 셧다운을 시작한 뒤(새 요청은 재시도 가능한 `503`, `/health`는 `503`) 연결을 우아하게 닫고, 유예가 지나면 실행 중인 요청을 취소하고 1초 뒤 연결을 끊습니다.
- **연결의 시간 제한과 개수 (제안, 2026-12-08)**: 느리거나 멈춘 클라이언트가 연결과 메모리를 붙잡지 못하도록 `HttpConfig`에 네 가지 한도를 둡니다. 시간 한도는 `None`으로 끌 수 있습니다.
  - 요청 머리(`header_read_timeout`, 기본 75초): 연결이 요청을 받을 수 있게 된 때(연결 직후, 유지 연결에서는 앞 응답을 보낸 뒤)부터 요청 줄과 헤더를 모두 받을 때까지입니다. 넘기면 응답 없이 연결을 닫습니다. 이 동작은 `hyper`의 것이라 오류 표(`hyperish/docs` `03-api-protocol.md` §4) 밖에 있습니다. 같은 시계가 유지 연결의 유휴 시간도 재므로 기본값을 흔한 프록시의 업스트림 유휴 한도(AWS ALB·nginx 60초)보다 길게 잡았습니다. 프록시가 먼저 닫아야, 오리진이 닫는 순간 프록시가 그 연결로 요청을 보내 `502`가 나는 일이 없습니다. 더 오래 유휴 연결을 두는 프록시(Google Cloud 부하 분산기 600초 등) 뒤에서는 그보다 길게 설정합니다. 같은 이유로 `orbic-msa`의 서비스 클라이언트는 재시도하지 않으므로 유휴 연결을 60초에 버립니다(`reqwest` 기본 90초). 이 시계는 `hyper`에 타이머(`hyper_util`의 `TokioTimer`)가 있어야 동작하며, 0.1.4까지는 타이머가 없어 `hyper`의 기본 30초가 적용되지 않았습니다.
  - 본문(`body_read_timeout`, 기본 60초): 머리를 받은 뒤 본문 전체가 도착할 때까지의 한 기한입니다. 읽기마다 새로 시작하는 한도는 가끔 한 바이트씩 보내는 클라이언트를 막지 못합니다. 넘기면 `400 invalid_request`로 답하고 연결을 닫습니다. 표에 `408`이 없어 본문을 읽지 못한 다른 경우와 같은 `400`을 씁니다. 1 MiB 본문이면 초당 18 KB 이상이어야 합니다.
  - 요청 실행(`request_timeout`, 기본 30초): 본문을 받은 뒤 파이프라인이 응답을 낼 때까지입니다. 페이지(`serge`)는 첫 바이트까지이고, 그 뒤의 스트리밍은 재지 않습니다. 넘기면 요청을 취소하고(핸들러 퓨처를 버림) `503 timeout`(공개 코드인 `Infra` 오류, `hyve::api::codes::TIMEOUT`)으로 답합니다. 일이 일부 실행됐을 수 있어 재시도 가능으로 표시하지 않으므로 `Retry-After`가 없습니다. `HttpApp::handle` 안에서 재므로 `TestClient`도 같은 답을 받습니다. 기본값이 셧다운 유예와 같아서, 제때 끝나는 요청은 드레인 중에 취소되지 않습니다.
  - 연결 수(`max_connections`, 기본 1024, 0은 조립 실패, `usize::MAX`는 한도 없음): 한도에 이르면 새 연결을 받지 않고, 커널의 대기열(listen backlog)에서 자리가 날 때까지 기다리게 합니다. 기본값은 기본 본문 상한(1 MiB)과 곱해 버퍼에 담기는 본문을 1 GiB로 묶고, 흔한 열린 파일 수의 기본 한도와 같습니다. 프로덕션 오리진은 프록시 뒤에 있으므로(아래 HTTP 오리진과 TLS) 프록시가 연결을 재사용하는 한 충분합니다. 셧다운은 한도에 걸려 있어도 멈춥니다.
  - [설정](../crates/orbic-adapter-http/src/config.rs) · [소켓](../crates/orbic-adapter-http/src/server.rs) · [느린 머리·유휴 연결·느린 본문·시간 초과·연결 한도 테스트](../crates/orbic-tests/tests/http.rs)
- **종료 신호 (제안, 2026-12-08)**: `orbic::shutdown_signal()`(`orbic_adapter_http::shutdown_signal`)은 Unix에서 SIGINT(Ctrl-C)나 SIGTERM, 그 밖에서는 Ctrl-C가 오면 끝나는 퓨처입니다. `docker stop`, Kubernetes, systemd는 SIGTERM을 보내므로, 서버의 `main`은 `orbic::serve(app, listener, orbic::shutdown_signal())`로 위의 드레인을 받습니다. `tokio::signal::ctrl_c()`만 기다리면 SIGTERM의 기본 동작이 드레인 없이 프로세스를 끝냅니다. 처리기는 퓨처를 처음 폴링할 때가 아니라 함수를 부를 때 설치하므로, 서버가 뜨는 중에 온 신호도 놓치지 않습니다. Tokio 런타임 안에서 부릅니다. Windows 분기는 컴파일만 확인했습니다(`x86_64-pc-windows-gnu`). 운영체제가 처리기 설치를 거부하면 그 신호는 기본 동작(종료)을 유지하고, 퓨처는 그 신호로 끝나지 않습니다.
  - 강제 종료까지의 시간: 오케스트레이터는 SIGTERM 뒤 정해진 시간이 지나면 SIGKILL을 보냅니다(`docker stop` 10초, Kubernetes `terminationGracePeriodSeconds` 30초, systemd `TimeoutStopSec` 90초가 기본). 실행 중인 요청을 끝까지 드레인하려면 이 시간이 `shutdown_grace`에 취소 유예 1초를 더한 것보다 길어야 합니다. 기본값(유예 30초)이면 Docker는 `docker stop -t 35`나 Compose의 `stop_grace_period: 35s`, Kubernetes는 `terminationGracePeriodSeconds: 35` 이상입니다. 짧게 둘 수 없으면 `shutdown_grace`와 `request_timeout`을 함께 줄입니다.
  - `hyve` 템플릿이 생성하는 서버는 별도 변경에서 이 함수로 바꿉니다. [신호](../crates/orbic-adapter-http/src/signal.rs) · [SIGTERM 드레인 테스트](../crates/orbic/tests/shutdown.rs)
- **패닉 (제안, 2026-12-25)**: 가드, 추출, 핸들러가 패닉하면 그 요청만 `500 internal_error`로 끝나고 연결과 서버는 계속 동작합니다. 0.1.5까지는 패닉이 연결의 작업을 끝내서 클라이언트는 응답 없이 끊긴 연결을 받았고(프록시 뒤에서는 `502`), `TestClient`와 인프로세스 호출에서는 패닉이 호출한 쪽으로 번졌습니다.
  - 잡는 곳은 `orbic-core`의 요청 진입점입니다(`orbic_core::catch_panic`). 그래서 두 레일과 인프로세스 호출, `TestClient`가 같은 답을 받습니다. 패닉은 다른 내부 결함과 같은 `Internal` 오류가 되므로 재시도 가능으로 표시하지 않고, 응답에는 패닉 메시지가 나가지 않습니다.
  - 기록: 표준 오류 출력에 두 줄이 남습니다. Rust의 패닉 훅이 파일과 줄 번호를 쓰고(orbic은 훅을 바꾸지 않음), `orbic-core`가 `requestId`와 함께 원문을 씁니다. 두 번째 줄은 가려지는 오류의 기존 기록 형식(`04-open-questions.md`, 로그)과 같습니다.
  - 언와인드하면서 요청이 쥐고 있던 것이 풀립니다. 열린 트랜잭션은 롤백되고, 멱등 키는 풀려 다시 시도할 수 있고, 실행 중 요청 수는 줄어듭니다.
  - 페이지(`serge`)는 파이프라인을 거치지 않으므로 `orbic-adapter-http`가 같은 함수로 잡습니다. 이때 페이지 요청의 가려진 오류도 이제 API처럼 원문을 표준 오류 출력에 남기고, 오류 봉투에 `requestId`를 싣습니다. 첫 바이트를 보낸 뒤 스트림이 패닉하면 상태 코드를 바꿀 수 없으므로, 스트림 오류와 같이 기록하고 응답을 끊습니다.
  - 한계: 언와인드로 잡으므로 `panic = "abort"` 프로필로 빌드한 서버는 패닉에 프로세스가 끝납니다. 핸들러가 `tokio::spawn`한 작업의 패닉은 그 작업의 `JoinError`이며 요청의 패닉이 아닙니다.
  - [구현](../crates/orbic-core/src/caught.rs) · [연결 유지·레일·멱등 키 테스트](../crates/orbic-tests/tests/panics.rs) · [페이지 테스트](../crates/orbic/tests/site.rs)
- **준비 상태 (제안, 2026-12-25)**: `GET /health/ready`는 이 서버가 지금 요청을 처리할 수 있는지를 데이터베이스까지 확인해 답합니다. `GET /health`는 그대로이며(확정, `04-open-questions.md`) 데이터베이스를 보지 않습니다.
  - 나누는 이유: 오케스트레이터는 생존 확인(liveness)이 실패하면 프로세스를 다시 시작하고, 준비 확인(readiness)이 실패하면 트래픽만 뺍니다. 데이터베이스 장애를 생존 확인에 넣으면 고칠 수 없는 문제로 모든 복제본이 다시 시작하고, 장애가 끝난 뒤 한꺼번에 연결합니다. 그래서 Kubernetes에서는 `livenessProbe`에 `/health`, `readinessProbe`에 `/health/ready`를 씁니다. 부하 분산기의 상태 확인에는 `/health/ready`를 씁니다.
  - 응답: 준비됐으면 `200 text/plain` `ok`, 데이터베이스가 답하지 않으면 `503` `database unavailable`, 셧다운이 시작됐으면 데이터베이스를 보지 않고 `503` `shutting down`입니다. 원인은 응답에 싣지 않고, 상태가 바뀔 때만 표준 오류 출력에 한 줄로 남깁니다. `/health`처럼 앱 루트 경로이며 가드·봉투·CORS·HTTPS 요구를 적용하지 않고 메트릭에 세지 않습니다.
  - 확인 방법: 풀에서 연결을 하나 받아 PostgreSQL은 `SELECT 1`, SQLite는 스키마 표를 읽습니다(파일을 실제로 읽음). 기한은 연결 대기를 포함해 800 ms(`HttpConfig::ready_timeout`)로, Kubernetes 프로브의 기본 제한 1초 안에 원인을 담은 답을 하기 위한 값입니다. 풀이 바닥나 그 안에 연결을 받지 못해도 준비되지 않은 것으로 답합니다. 그 서버는 다른 요청에도 연결을 줄 수 없기 때문입니다.
  - 인증 없이 열려 있으므로 확인은 한 번에 하나만 하고, 결과를 1초 동안 함께 씁니다. 그래서 요청이 아무리 많아도 데이터베이스에는 초당 한 번까지만 묻습니다.
  - 대상: `orbic::serve`와 `TestClient`가 앱에 `provide`된 모든 `Db`를 찾아 확인합니다. 루트가 아니라 컴포넌트에 준 것도 포함하고, 같은 풀은 한 번만 봅니다. `Db`가 없는 앱은 요청을 받는 중이면 준비된 것입니다. `HttpApp`을 직접 만들면 `HttpApp::ready_when(이름, 확인)`으로 더합니다. 어댑터는 데이터베이스를 모르고 확인 함수만 받습니다. Redis/Valkey, 객체 저장소 같은 다른 의존은 확인하지 않습니다.
  - `orbic-msa`의 서비스 클라이언트는 전처럼 `/health`를 확인합니다. 데이터베이스 장애로 모든 복제본을 후보에서 빼면, 데이터베이스를 쓰지 않는 호출까지 실패하기 때문입니다.
  - 앱 라우트가 `/health/ready`와 겹치면 `/health`와 같이 HTTP 앱을 만들 때 실패합니다.
  - [구현](../crates/orbic-adapter-http/src/ready.rs) · [데이터베이스 장애 테스트](../crates/orbic-tests/tests/readiness.rs)

- **요청 추적 (제안, 2026-12-25)**: 앱 루트에 `hyve::trace::Tracer`를 제공하면 HTTP 요청마다 스팬 하나가 생기고, 라우트·상태 코드·걸린 시간이 남습니다. 0.1.5까지는 라우트에 닿은 API 요청만 스팬을 열었고 상태와 시간이 없었으며, 페이지 요청은 들어온 `traceparent`를 버렸습니다.
  - 스팬을 여는 곳은 상태 코드를 아는 `orbic-adapter-http`입니다. 파이프라인은 어댑터가 연 스팬 안에서 돌고(`RequestMeta::span`) 새로 열지 않습니다. 그래서 핸들러의 로그, 하위 호출의 `traceparent`, 스팬이 모두 같은 ID를 씁니다. HTTP를 거치지 않는 호출(인프로세스, 스케줄)은 지금처럼 파이프라인이 엽니다.
  - 이름은 `GET /v1/projects/{id}`처럼 메서드와 라우트 패턴입니다. 맞는 라우트가 없으면 메서드만 씁니다. 실제 경로와 쿼리는 어디에도 넣지 않습니다. 비밀번호 재설정 링크처럼 경로에 비밀이 들어갈 수 있고, 경로마다 이름이 달라지면 집계할 수 없기 때문입니다.
  - 스팬이 닫히기 직전에 `http.server.request.duration` 기록(`Kind::Gauge`, 초)이 하나 나옵니다. 필드는 OpenTelemetry의 HTTP 규약을 따라 `http.request.method`, `http.route`(있을 때), `http.response.status_code`, `error.type`(5xx에서 클라이언트가 받은 오류 코드. 가려진 원문은 `requestId`로 표준 오류 출력에서 찾음)입니다. 응답을 만들지 못하고 끝난 요청(클라이언트가 끊음, 종료 유예가 지남)은 상태 코드 없이 `error.type`이 `cancelled`입니다. 4xx는 서버의 오류로 표시하지 않습니다.
  - 시간은 본문을 다 읽은 때부터 응답 헤더를 만들 때까지입니다(`/metrics`와 같은 구간). 스트리밍 SSR의 본문은 페이지 스팬이 따로 재며, 요청 스팬의 자식으로 스트림이 끝날 때 닫힙니다.
  - 405, 413, 415, HTTPS 거부, `503 timeout`처럼 핸들러에 닿지 않은 요청도 남습니다. 서비스 간 호출이 바이너리를 거절당해 JSON으로 다시 보내면 받는 쪽에는 `415`와 재시도, 두 스팬이 남습니다. `/health`, `/health/ready`, `/metrics`, OpenAPI 문서는 `/metrics`에서와 같이 뺍니다. hyper가 거절한 잘못된 HTTP와 본문을 보내다 끊은 요청도 스팬이 없습니다.
  - 들어온 W3C `traceparent`는 API와 페이지 모두에서 부모로 받고 표본 추출 여부도 따릅니다. 형식이 틀리면 새 추적을 시작합니다. 누가 보냈는지는 가리지 않으므로, 외부에서 온 값을 믿지 않으려면 경계의 프록시가 이 헤더를 지웁니다. `tracestate`는 읽지도 넘기지도 않습니다.
  - 컴포넌트에 따로 제공한 `Tracer`는 그 컴포넌트의 스팬을 온전히 받습니다. 루트에도 있으면 이 스팬은 요청 스팬의 자식이고, 루트에 없으면 어댑터는 스팬을 열지 않고 지금처럼 파이프라인만 엽니다. 상태와 시간은 루트의 `Tracer`에만 남습니다. `Tracer`가 없으면 어댑터가 하는 일은 없습니다. [추적 테스트](../crates/orbic-tests/tests/tracing.rs)
- **OTLP 내보내기 (제안, 2026-12-25)**: `orbic`의 `otlp` 피처(기본 꺼짐)를 켜고 `OTEL_EXPORTER_OTLP_ENDPOINT`(또는 `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`)를 정하면, `orbic::serve`가 위의 스팬을 OTLP/HTTP(protobuf)로 보냅니다. 앱 코드는 바꾸지 않습니다.
  - 꺼졌을 때의 비용: 피처가 꺼지면 의존성도 코드도 없습니다. 피처를 켜고 주소를 정하지 않으면(또는 `OTEL_SDK_DISABLED=true`, `OTEL_TRACES_EXPORTER=none`) `Tracer`를 제공하지 않으므로 스레드도 연결도 요청별 작업도 없습니다.
  - 설정은 OpenTelemetry 표준 환경 변수를 그대로 읽습니다. `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_EXPORTER_OTLP_TIMEOUT`(기본 10초), `OTEL_BSP_*`(대기열 2048, 묶음 512, 주기 5초)입니다. `hyve.toml`에 따로 키를 두지 않는 이유는 수집기와 운영 도구가 이 변수들을 이미 넣어 주기 때문입니다. 주소가 `http://`나 `https://`로 시작하지 않거나, 지원하지 않는 프로토콜(`grpc`, `http/json`)이나 내보내기(`zipkin` 등)를 고르거나, 기다릴 시간이 숫자가 아니면 시작할 때 오류입니다. 표본은 호출한 쪽이 뺀 추적만 빼고 모두 보내는 방식(`parentbased_always_on`, 또는 비율이 없거나 1인 `parentbased_traceidratio`) 하나이며, `OTEL_TRACES_SAMPLER`가 다른 것을 요구하면 정한 것보다 많이 보내지 않도록 이것도 시작할 때 오류입니다. 비율은 수집기에서 정합니다. 압축은 하지 않으며 `OTEL_EXPORTER_OTLP_COMPRESSION`은 무시합니다.
  - 앱이 루트에 자기 `Tracer`를 제공했으면 `serve`는 그것을 바꾸지 않습니다. 둘 다 쓰려면 `Otlp::from_env()`로 만들어 자기 `Tracer`에서 `otlp.record(record)`로 넘기고, 끝날 때 `otlp.shutdown().await`를 부릅니다.
  - 옮기는 규칙: 스팬은 스팬으로(HTTP 요청은 `SERVER`, 나머지는 `INTERNAL`), 로그와 `Count`·`Gauge`는 그 스팬의 이벤트로 붙습니다(스팬마다 128개까지, 넘으면 버린 수를 적음). `requestId`는 `orbic.request_id` 속성이라 표준 오류 출력의 기록과 이어집니다. OTLP의 지표와 로그 신호는 보내지 않습니다. 부모가 표본에서 뺀 추적은 보내지 않습니다.
  - 요청은 전송을 기다리지 않습니다. 끝난 스팬은 유한한 대기열에 넣고 전용 스레드가 묶어 보내며, 대기열이 차면 버립니다. 수집기에 닿지 못하면 실패가 시작될 때와 회복될 때 표준 오류 출력에 한 줄씩 남깁니다. 정상 종료는 드레인이 끝난 뒤 남은 스팬을 최대 5초 동안 보냅니다. 오케스트레이터의 종료 시간에 이만큼을 더합니다. [내보내기 테스트](../crates/orbic-otlp/tests/export.rs)

<a id="http-origin"></a>

### HTTP 오리진과 TLS (확정, 2026-11-26)

Phase 1~2의 프로덕션 오리진은 네이티브 `HttpApp`의 HTTP/1.1 리스너입니다. 외부 HTTPS의 인증서와 ALPN(`h2` 또는 `http/1.1`)은 앞단 프록시가 소유합니다. 프록시는 전달 헤더를 직접 설정하고 접근이 제한된 오리진으로 HTTP/1.1을 전달합니다. 오리진은 설정된 프록시의 피어 주소와 HTTPS 스킴을 확인합니다. 개발 루프백 및 기존 헬스·메트릭 예외는 §1의 규칙을 따릅니다. Phase 2는 오리진 자체 TLS·HTTP/2 리스너를 제공하지 않습니다. SSR 청크는 프록시가 버퍼링하지 않고 전달하며, 클라이언트 해제는 오리진 요청 취소로 전파해야 합니다. [현재 리스너](../crates/orbic-adapter-http/src/server.rs) · [HTTP/2의 TLS 협상](https://www.rfc-editor.org/rfc/rfc9113.html#section-3.2)

## 2. 호환 어댑터 구성

| 영역 | 코어 추상화 (`orbic-*`) | 호환 어댑터 및 동작 방식 |
|---|---|---|
| **Dual-Rail API 전송** | `hyve-api` + `orbic-core` | • **표준 레일**: 외부 호환용 **HTTP/JSON** (`hyperish/docs` `03-api-protocol.md` 준수: 커서 페이지네이션, `expectedVersion` 낙관적 잠금, `RateLimit-*` 헤더)<br>• **고속 레일**: `serge` ↔ `orbic` 인라인 서버 함수 및 MSA 호출 시 **`hyve-serde` 제로카피 바이너리** 직결(요청-응답은 `orbic-adapter-http`의 바이너리 본문, 스키마가 어긋나면 표준 레일로 폴백). 두 레일은 같은 경로에서 미디어 타입으로 구분하며, 와이어 형식은 `hyve/docs/03-adapters-and-pipeline.md` §3을 따름 및 클라이언트 언마운트 시 종단 간 취소(`CancellationToken`) 전파 |
| **Dual-Rail 실시간 (WT / WS)** | `orbic-realtime` (`seq`, 룸 상태, 중복 제거) | **WebTransport(HTTP/3 QUIC 다중 스트림·데이터그램)**를 1순위로 연결하고, QUIC/UDP가 차단된 네트워크에서는 **WebSocket**(`04-realtime-communication.md`)으로 자동 폴백. 고속 레일은 폴백 WS에서도 `hyve-serde` 바이너리 프레임을 유지하고, JSON 텍스트 프레임은 외부 클라이언트용 표준 레일에만 씀. 브라우저 WebTransport도 커스텀 인증 헤더를 보낼 수 없으므로 동일한 `?ticket=` 일회용 티켓 핸드셰이크를 쓰며, 폴백 전환 시에도 `seq`·중복 제거 `id` 연속성을 유지 |
| **인증·세션 (`orbic-auth`)** | `orbic-auth` + `orbic-cache` | 웹(`HttpOnly` 쿠키 + `X-CSRF-Token`)과 네이티브/CLI(`Bearer` 토큰) 이중 전송 어댑터. 즉시 철회 보장을 위해 **Opaque 세션의 권위 저장소 직접 조회를 기본**(단일 노드는 인프로세스 저장소, 멀티 레플리카는 L2 Redis/Valkey)으로 하며, 멀티 레플리카에서 L1 캐싱 옵트인 시 초단기 TTL·단절 시 L1 전체 플러시·노출 창 명시(`02-core-contracts.md` §6). 세션·CSRF·리프레시 토큰은 OS의 암호학적 난수원에서 만든 256비트 값이며(`hyperish/docs` `03-api-protocol.md` §3의 64비트 이상 요구를 충족) `Ulid` 같은 식별용 ID를 쓰지 않음. 세션을 철회하면 같은 계열의 리프레시 토큰도 폐기함. 단일 노드의 인프로세스 저장소는 프로세스를 재시작하면 세션이 사라짐. 앱의 DB에 두면 남음(아래, 제안 2026-12-25) |
| **DB & Cache** | `orbic-db`, `orbic-cache` (Phase 1 캐시 규칙, 제안 2026-11-24: TTL은 적재를 시작한 때부터 세고, 0이면 동시 적재만 합치고 저장하지 않으며, 오류는 저장하지 않고, 한 키에는 한 타입의 값만 둠) | **PostgreSQL** 및 **SQLite/LibSQL** 드라이버 어댑터(`#[table]` 체이닝 + `sql!` 매크로), **L1 인메모리(`quick_cache` S3-FIFO) + L2 `Redis/Valkey`(`fred` RESP3)** Tiered 캐시 어댑터(Singleflight·태그 무효화) |
| **Storage · Jobs · Notify** | `orbic-storage`, `orbic-jobs`, `orbic-notify` | 로컬 파일 저장 및 S3 호환 멀티파트 업로드(크기·체크섬 검증 후 활성화), 지연·재시도·DLQ 작업 큐 및 Cron 스케줄러, 이메일·푸시(APNs/FCM)·HMAC 웹훅 어댑터 |
| **`serge` 웹 서빙** | `orbic-adapter-serge` | Phase 2에서 버전이 맞는 번들을 마운트하고 라우트 가드 실행 뒤 정적 HTML 또는 SSR 스트림을 제공합니다. HTTP 응답과 취소는 Orbic이 소유합니다. [번들·서빙 v1](https://github.com/hyperish/serge/blob/main/docs/03-adapters-and-pipeline.md#bundle-v1) · [SSR 타입](https://github.com/hyperish/serge/blob/main/docs/03-adapters-and-pipeline.md#ssr-v1) |

- **DB 세션 저장소 (제안, 2026-12-25)**: 세션을 앱의 PostgreSQL이나 SQLite에 둡니다. 서버를 다시 시작하거나 배포해도 로그인이 유지되고, 같은 DB를 쓰는 서버들이 세션을 함께 씁니다. 0.1.5까지는 Redis 없이는 재시작할 때마다 모두 로그아웃됐습니다.
  - 켜는 법은 한 줄입니다: `Cache::in_memory().with_sessions(DbSessions::new(&db).await?)`. `sign_in`, `sign_out`, `refresh`, `current`, `AuthGuard`는 그대로 씁니다. 기본값은 바꾸지 않습니다(인프로세스). Redis를 쓰는 `Cache`에 붙이면 세션만 DB로 갑니다. 이런 앱의 테스트는 Redis를 쓸 때처럼 `TestClient::as_user` 대신 `as_user_async(user).await?`로 로그인합니다(동기 `as_user`는 패닉).
  - `orbic-cache`는 저장소의 계약(`SessionBackend`)만 알고, SQL은 `orbic-auth`에 있습니다. DB가 권위 저장소이므로 가드는 요청마다 DB에서 세션을 읽습니다(기본 키 조회 한 번). 철회는 다음 요청부터 모든 서버에 적용됩니다. DB가 답하지 않으면 `401`이 아니라 재시도 가능한 `503`입니다.
  - 테이블은 `orbic_sessions` 하나이며 `DbSessions::new`가 없을 때만 만듭니다(`orbic_jobs`와 같은 방식). 이미 있으면 DDL을 실행하지 않으므로, 권한을 나눈 배포에서는 소유자 계정으로 한 번 만든 뒤 서버에는 `SELECT`·`INSERT`·`UPDATE`·`DELETE`만 주면 됩니다. 토큰은 지금처럼 SHA-256으로만 저장하고, 만료는 서버들의 시계가 아니라 DB의 시계로 판정합니다.
  - 유휴 연장은 만료가 1분(유휴 시간이 10분보다 짧으면 그 10분의 1) 넘게 달라질 때만 씁니다. 배포로 유휴 시간을 줄였으면 기존 세션도 다음 요청부터 줄어든 시간을 따릅니다. 그래서 계속 쓰는 세션도 쓰기는 분당 한 번 이하이고, 그만큼 일찍 만료될 수 있습니다.
  - 리프레시 토큰 회전은 옛 기록이 읽었을 때 그대로인 경우에만 바꾸는 한 트랜잭션입니다. 같은 토큰을 동시에 두 서버에 보내면 하나만 성공하고, 진 쪽이 재사용으로 보아 그 계열을 모두 철회합니다(인프로세스·Redis와 같은 규칙). PostgreSQL에서는 계열마다 권고 잠금을 잡아, 철회와 동시에 진행되던 회전이 새 세션을 남기지 못하게 합니다.
  - 만료된 행은 로그인할 때마다 100개까지 지웁니다. 로그인 한 번이 만드는 행은 많아야 둘이므로 쌓이지 않습니다.
  - 저장한 기록에는 사용자 타입의 지문이 붙습니다. 배포로 `SessionUser` 타입의 필드가 바뀌면 옛 세션은 `401`이 되어 다시 로그인합니다. 지문이 없던 때는 바뀐 타입으로 읽어 `500`이 나거나 다른 값으로 읽힐 수 있었습니다. 같은 코드를 쓰는 Redis에도 적용되며, 그래서 0.1.5가 Redis에 남긴 세션은 올릴 때 한 번 끝납니다.
  - `sign_in`, `refresh`, `sign_out`은 핸들러가 연 `db.tx`가 끝난 뒤에 부릅니다. 자기 연결을 따로 쓰므로 그 트랜잭션과 함께 롤백되지 않고, 쓰기가 한 번에 하나인 SQLite에서는 안에서 부르면 서로 기다리다 실패합니다(파일 DB는 5초 뒤 `500`).
  - 이것만으로 여러 복제본을 지원하지는 않습니다. 멱등 키와 `RateLimit`는 여전히 프로세스마다이므로, `Cache::from_env`는 Redis 없이 `HYPERISH_ORBIC_REPLICAS`가 2 이상이면 지금처럼 시작을 거부합니다. [저장소](../crates/orbic-auth/src/store.rs) · [두 엔진의 테스트](../crates/orbic-tests/tests/sessions.rs)

<a id="deployment-storage"></a>

## 3. 배포 환경과 파일 저장 (확정, 2026-11-26)

Orbic의 배포 단위는 네이티브 HTTP 서버 실행 파일입니다. 앱 운영자가 서버를 실행할 환경과 앞단 프록시를 선택합니다. 프록시를 거칠 때에도 가드·쿠키·두 레일·요청 취소는 직접 연결과 같은 결과를 내야 합니다. [HTTP 오리진 계약](#http-origin)

Phase 2의 `orbic-storage`는 대용량 파일을 다루는 앱이 선택합니다. 로컬 디스크에 저장할 수 있고, 객체 저장소를 선택한 앱은 S3 호환 엔드포인트를 설정합니다. 멀티파트 업로드는 권한 확인 후 파트별 서명 URL을 발급하고, 재시도 시 같은 업로드를 이어갑니다. 전체 크기와 SHA-256을 검증한 뒤에만 파일을 공개합니다.

앱이 `orbic`의 `storage` 피처를 켜면 `orbic::storage::DiskStorage`를, `storage-s3`를 켜면 `ObjectStorage`도 쓸 수 있습니다. 가드가 인증한 `Principal`과 예상 `Integrity`로 업로드를 시작하고 재시도할 때 같은 ID를 사용합니다. 앱 전용 디렉터리 또는 비공개 버킷에 저장합니다. 디스크에서는 `open`, 객체 저장소에서는 `download_url`이 소유권과 검증 완료 상태를 확인합니다. 디스크의 파트 교체와 파일 공개는 이름 변경 한 번으로 일어나므로, 취소되거나 실패한 파트 쓰기는 이전 파트나 끝까지 쓴 새 파트를 남기고 일부만 쓴 파트는 남기지 않습니다. 임시 파일 생성, 이름 변경, 삭제를 포함한 디스크의 파일 시스템 호출은 Tokio 블로킹 풀에서 실행해 느린 디스크나 네트워크 파일 시스템에서도 런타임 작업 스레드를 막지 않습니다. 파일 핸들 닫기와 취소된 쓰기가 남긴 임시 파일 삭제는 예외로, 핸들을 놓거나 작업을 취소한 스레드에서 실행합니다. `bash scripts/test-storage-s3.sh`는 임시 로컬 서버에서 실제 서명 PUT, 파트 교체, 재개, 완료와 다운로드 검사를 실행합니다. [디스크](../crates/orbic-storage/src/disk.rs) · [객체 저장소](../crates/orbic-storage/src/object.rs) · [통합 테스트](../crates/orbic-storage/tests/object.rs)

## 4. 지연 작업과 분산 스케줄러

`jobs` 피처를 켜고 앱에 `Db`를 제공하면 `orbic::serve`가 컴포넌트에 등록된 `.every`와 UTC cron 작업을 실행합니다. 스케줄 갱신과 작업 추가는 같은 트랜잭션을 사용합니다. SQLite 파일 또는 PostgreSQL을 공유하는 두 서버가 같은 시각에 깨어나도 그 회차의 작업은 하나만 생깁니다. `TestClient`는 타이머를 시작하지 않습니다. `.every`의 스케줄 이름은 핸들러의 타입 이름입니다. 한 컴포넌트 안에서 같은 이름이 반복되면(한 함수 안의 클로저들) 선언 순서대로 `#2`, `#3`을 붙이므로, 그 선언의 순서를 바꾸면 이름도 바뀝니다. 바뀌지 않는 이름이 필요하면 `.scheduled(이름, Schedule::every(..), 핸들러)`를 씁니다(`orbic::Schedule`, `jobs` 피처). 명시한 이름이 겹치면 조립 오류입니다(확정, 2026-11-30). [서버 조립 테스트](../crates/orbic/tests/schedules.rs)

`orbic::jobs::JobQueue`는 작업 ID, 실행 예정 시각, 시도 횟수와 처리 결과를 DB에 보관합니다. 워커는 임대한 작업만 갱신하거나 완료할 수 있습니다. 임대 만료 뒤 재실행될 수 있으므로 외부 쓰기에는 같은 작업 ID를 멱등 키로 사용합니다. 재시도 한도에 이르면 데드레터로, 외부 효과가 불명확하면 조정 대기 상태로 보관합니다. [두 데이터베이스의 워커 경쟁·재시도 테스트](../crates/orbic-jobs/tests/queue.rs)

## 5. Serge 프로덕션 UI

`serge` 피처를 켠 서버는 `orbic::site::SergeHost::open(root, policies, handler)`로 확인한 호스트를 앱 루트에 제공합니다. `Policies::public`, `guard`, `reserve`로 공개 그룹과 보호 경로, 추가 API 접두어를 지정합니다. SSR 핸들러는 번들과 같은 빌드 ID를 반환합니다. `reload`는 해시·파일·라우트·권한·빌드 ID 검사가 끝난 뒤에만 새 번들로 바꿉니다. [SSR 스트림·연결 종료와 가드 통합 테스트](../crates/orbic/tests/site.rs)

### 서비스 간 보상 작업

`jobs` 피처의 `JobQueue::sagas()`는 각 서비스의 실행·보상 작업 이름과 요청 입력을 같은 DB에 저장합니다. 호출자는 재시도에도 같은 Saga ID를 사용합니다. 워커는 `claim` 또는 `run_once`로 자신의 작업을 받고 외부 호출에 `Work::key`를 멱등 키로 전달합니다. 확실한 거부는 이미 커밋한 단계를 역순으로 보상합니다. 결과가 불분명한 호출과 자동 보상할 수 없는 단계는 `Reconcile`에 머무릅니다. 서비스에서 실제 결과를 조회한 뒤 `resolve(id, revision, decision)`을 호출해야 다음 단계로 넘어갑니다. SQLite와 PostgreSQL에서 중복 시작, 워커 경합·재시작, 취소 중 커밋 확인, 역순 보상과 오래된 워커·재조정 결과 거부를 검사합니다. [서비스 보상 테스트](../crates/orbic-jobs/tests/saga.rs)

## 5. 실시간 룸

`orbic/realtime`을 켜고 `Rooms::new(db, cache, retention)`으로 이벤트 보관 개수를 정합니다. `Rooms::define`의 리듀서는 기존 상태·주체·명령에서 새 상태와 이벤트를 계산합니다. 컴포넌트의 인증 가드 아래에 `.room(path, definition)`을 등록하면 해당 경로의 POST가 30초 동안 한 번 쓸 수 있는 티켓을 발급합니다. 서버는 티켓 해시를 보관하며 연결 중에도 세션 철회를 확인합니다.

`RoomServer`는 앱이 제공한 TLS 인증서로 WebTransport를 받고, 루프백 WebSocket을 함께 엽니다. TLS 종단에 직접 연결할 때는 `accept_websocket`을 사용합니다. 브라우저와 네이티브의 `serge::realtime::subscribe`는 연결마다 티켓을 새로 받아 마지막 적용 순번부터 재개합니다. 누락분이 보관 기간을 벗어나면 일관된 스냅샷이 도착합니다. 같은 룸·주체·요청 ID의 명령은 DB 트랜잭션에서 한 번 적용됩니다. 순서가 필요한 명령과 확인 응답은 신뢰성 있는 스트림을 사용합니다. [서버](../crates/orbic-realtime/src/lib.rs) · [SQLite·PostgreSQL 회귀 테스트](../crates/orbic-realtime/src/store/tests.rs)

## 6. 서비스 간 RPC와 이벤트

앱이 `orbic/msa`를 켜면 `Service::discover(&[url_a, url_b]).await?`로 같은 서비스를 제공하는 주소를 등록할 수 있습니다. 각 URL에는 컴포넌트 접두사를 포함합니다. `bearer`로 호출 주체를 설정하고 `hyve::api::provide_transport`로 제공하면 일반 서버 함수 스텁을 그대로 호출합니다. `monitor`는 종료 토큰을 받으며 각 복제본의 `/health`를 주기적으로 확인합니다. `replace`로 실행 중 주소 목록을 교체할 수 있습니다. 한 호출은 같은 복제본에서 바이너리를 먼저 시도하고 415일 때만 JSON으로 한 번 다시 보냅니다. 요청 ID와 W3C `traceparent`가 다음 서비스까지 이어집니다. [실행 테스트](../crates/orbic/tests/msa.rs) · [W3C Trace Context](https://www.w3.org/TR/trace-context/)

`EventBus::publish_in(&tx, topic, producer, id, payload)`는 업무 데이터와 이벤트를 한 트랜잭션으로 커밋합니다. `consume(topic, group, handler)`는 핸들러에 `Tx`를 전달하고 성공하면 그 그룹의 순번을 같은 트랜잭션에서 갱신합니다. 실패하거나 작업이 취소되면 양쪽 모두 롤백합니다. 각 소비 그룹은 독립적으로 진행하며 외부 시스템으로 보내는 작업에는 이벤트 ID를 멱등 키로 사용할 수 있습니다. [이벤트 구현](../crates/orbic-msa/src/events.rs)

## 7. 이메일·푸시·웹훅

`orbic/notify`에는 로컬 SMTP 수신함과 TLS SMTP 릴레이, 앱이 지정한 JSON 메일 API, APNs와 FCM v1 전송이 있습니다. APNs에는 앱의 공급자 JWT와 대상 토큰, FCM에는 OAuth 액세스 토큰을 호출할 때 전달합니다. Live Activity의 토픽과 HTTP/2 헤더는 어댑터가 생성합니다. 인증 정보는 앱이 관리합니다. 인수 테스트는 루프백 SMTP·HTTP/1.1·HTTP/2 수신기에서 메일 원문과 각 요청의 헤더·본문을 검사합니다. [알림 인수 테스트](../crates/orbic-notify/src/push/tests.rs) · [APNs 요청 규약](https://developer.apple.com/documentation/usernotifications/sending-notification-requests-to-apns) · [FCM HTTP v1](https://firebase.google.com/docs/cloud-messaging/send/v1-api)

서명 웹훅 POST 핸들러는 `Delivery`를 인자로 받아 `Webhooks::accept`에 전달합니다. 검증 대상은 원문 바이트와 발송자가 서명한 ID·타임스탬프입니다. 유효 시간은 5분이며 키 교체 기간에 여러 키를 받을 수 있습니다. 같은 발송자의 같은 ID와 본문은 재처리하지 않습니다. 수신 기록과 업무 데이터 변경은 SQLite 또는 PostgreSQL에서 같은 트랜잭션에 저장합니다. [실제 HTTP 수신 테스트](../crates/orbic/tests/webhooks.rs) · [Standard Webhooks 명세](https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md)

### 실시간 힌트와 독립 명령 스트림

방의 `on_hint`에 등록한 핸들러는 현재 세션과 경로의 권한을 다시 확인한 후 1 KiB 이내의 힌트 프레임에 응답합니다. `send_hint`는 WebTransport에서 데이터그램을 쓰며, 힌트를 놓쳐도 영속 순번과 복구 커서는 그대로입니다. `send_stream`은 별도 단방향 스트림으로 명령 하나를 전송합니다. 같은 명령 ID를 다른 스트림이나 WebSocket으로 재전송해도 쓰기 트랜잭션은 한 번만 커밋됩니다. 세션당 동시 입력 스트림 수는 네 개, 명령 프레임 상한은 64 KiB입니다. 브라우저와 네이티브 클라이언트 모두 협상 결과에 따라 WebSocket으로 전환합니다. [서버 구현](../crates/orbic-realtime/src/lib.rs)
