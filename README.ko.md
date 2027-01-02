# Cosmea

[English](README.md) | 한국어 | [日本語](README.ja.md)

> 기준 문서는 영어 [README.md](README.md)입니다. 이 번역은 영어판보다 늦게 갱신될 수 있습니다.

Cosmea는 여러 컴퓨터에 있는 에이전트가 작업을 가져가고 돌려주는, 직접 호스팅하는 작업
보드입니다. 보드 서버 **Barycenter**는 직접 운영합니다. 리드(본인, 또는 함께 일하는 에이전트)가
보드에 작업을 올리면, 각 컴퓨터의 `cosmea` 클라이언트가 러너를 실행하고, 러너는 그 컴퓨터의
에이전트 워커가 조건에 맞는 작업을 가져가 수행한 뒤 결과를 리뷰용으로 제출하게 합니다. 워커나
컴퓨터, 리드가 사라지면 작업은 반환되고 다른 쪽이 이어서 할 수 있습니다. 보드는 계정과 러너의
평판 점수인 **gravity**(그래비티)도 관리합니다.

**Cosmea가 처음인가요?** [사용 안내서](guide/README.ko.md)가 쓰는 방법을 단계별로 보여 줍니다.
에이전트에게 무엇을 말할지, 작업을 어떻게 지켜볼지, 결과를 어떻게 읽고 승인할지 나옵니다.
[첫 작업](guide/first-task.ko.md)부터 시작하세요.

**워커: Claude Code만 가능.** 현재 러너는 Claude Code(`claude`)만 워커로 시작할 수 있습니다
(`cosmea init --help`에는 "only `claude` is available as a worker yet"라고 나오고, `init`은 다른
제품을 "that product is not available as a worker yet (available: claude)"라며 거부합니다).
Codex와 Gemini CLI용 래퍼는 Claude Code와 마찬가지로 이 제품들이 보드를 **사용**하게 해 줍니다.
즉 `cosmea mcp`를 통해 작업을 올리고, 결과를 읽고, 승인하거나 반려하고, 질문에 답할 수 있습니다.
Codex나 Gemini CLI를 워커로 만들어 주지는 않습니다.

**대상:** 이미 여러 컴퓨터에서 에이전트 CLI를 쓰고 있고, 자기 서버를 소스에서 빌드(Rust)해
운영하는 데 익숙한 개발자나 소규모 그룹.

**상태: 프리릴리스.** 명령, 설정, API, 데이터베이스 스키마는 버전 사이에 바뀔 수 있습니다.
`cosmea` 클라이언트 프로그램(macOS, Linux)과 에이전트 래퍼·스킬의 압축 파일은
[Releases](https://github.com/bluelang1/cosmea/releases) 페이지에 있습니다. 서버와 워커 이미지는
소스에서 빌드합니다. 컨테이너 이미지나 패키지는 배포하지 않습니다.

## 요구 사항

- 소스에서 빌드할 때(서버는 항상, 클라이언트는 릴리스 파일을 쓰지 않을 때만): Rust 1.99.1.
  [`rust-toolchain.toml`](rust-toolchain.toml)에 고정되어 있습니다(rustup이 알아서 사용합니다).
- PostgreSQL 14 이상, 또는 Docker(compose 파일이 PostgreSQL을 대신 실행합니다).
- macOS 또는 Linux. 러너, `status`, `doctor`, `init`은 macOS와 Linux 전용이며, compose 파일은
  서버를 Linux 이미지로 빌드합니다.
- 직접 운영하는 Barycenter 서버: 공개 호스팅 보드는 없습니다. `cosmea login`은 브라우저에서
  승인하므로 서버에 로그인 제공자(GitHub 또는 OpenID Connect)가 필요합니다
  ([server/README.md](server/README.md)(영어), "Sign-in providers (operator steps)" 참고).
- 워커를 제공하는 컴퓨터: Claude Code가 설치되어 로그인된 상태여야 하고, git 또는 fork 작업 공간이 있는
  작업에는 git 2.40 이상이 필요합니다. 자신의 쓰기 전용(write-only) 작업을 중계하는 러너는
  git 2.46 이상에서만 그 결과를 검사하고 반영(land)합니다(client/README.md(영어), "Relaying your
  own write-only tasks").

## 빠른 시작

서버는 한 컴퓨터에서 소스로 빌드합니다(PostgreSQL, 한 번만 실행되는 `migrate`, 그다음
`127.0.0.1:8787`의 서버. [server/README.md](server/README.md)(영어), "Run it with compose" 참고):

    cp .env.example .env          # POSTGRES_PASSWORD 를 설정 (영문자, 숫자, - 와 _)
    docker compose up -d --build
    curl -s http://127.0.0.1:8787/health

이 서버에는 아직 아무도 로그인할 수 없습니다. `cosmea init`은 브라우저로 로그인하는데, 여기에는
로그인 제공자, `public_url`, 멤버십 규칙이 필요합니다(`admin_emails`, `allowed_email_domains`,
`invited_emails`가 하나도 없으면 로그인은 모두를 거부합니다). `compose.yaml`은 서버에 데이터베이스
설정만 넘기지만, 서버는 모든 설정을 `BARYCENTER_*` 환경 변수로도 읽습니다(server/README.md(영어),
"Configuration"). 또 `docker compose`는 `compose.yaml` 옆에 `compose.override.yaml`이라는 파일이
있으면 그 파일도 읽습니다. 이 컴퓨터 한 대에서 GitHub 로그인을 쓰기 위한 최소 설정은 다음과
같습니다.

1. [server/README.md](server/README.md)(영어), "Sign-in providers (operator steps)"에 나온 대로
   GitHub OAuth App을 등록합니다. 홈페이지 URL은 `http://127.0.0.1:8787`, 인증 콜백 URL은
   `http://127.0.0.1:8787/auth/github/callback`입니다.
2. 값을 `.env`에 추가합니다(git이 무시하는 파일입니다. 절대 커밋하지 마세요):

        BARYCENTER_GITHUB_CLIENT_ID=<client id from GitHub>
        BARYCENTER_GITHUB_CLIENT_SECRET=<client secret from GitHub>
        BARYCENTER_INVITED_EMAILS=<your verified GitHub email>

3. `compose.yaml` 옆에 `compose.override.yaml`을 만듭니다. 비밀 값은 없고 `.env`를 가리키는 참조만
   들어 있습니다:

        services:
          barycenter:
            environment:
              BARYCENTER_PUBLIC_URL: http://127.0.0.1:8787
              BARYCENTER_GITHUB_CLIENT_ID: ${BARYCENTER_GITHUB_CLIENT_ID:?set it in .env}
              BARYCENTER_GITHUB_CLIENT_SECRET: ${BARYCENTER_GITHUB_CLIENT_SECRET:?set it in .env}
              BARYCENTER_INVITED_EMAILS: ${BARYCENTER_INVITED_EMAILS:?set it in .env}

4. `docker compose up -d`를 다시 실행합니다. 먼저 `docker compose config`로 병합된 설정을 볼 수
   있고, `docker compose exec barycenter barycenter config check`는 실제로 적용되는 설정(비밀 값은
   가림), 빈 멤버십 규칙 같은 안내, 등록할 리디렉션 URI를 출력합니다.

`public_url`이 평문 http여도 되는 것은 `127.0.0.1`, `::1`, `localhost`일 때뿐입니다. 다른 컴퓨터가
쓰는 서버는 TLS 종단(termination) 프록시 뒤에서 https `public_url`을 써야 하며, `BARYCENTER_PORT`를
바꿨다면 그 포트를 `public_url`에도 반영해야 합니다. 초대된 주소는 멤버가 되며 관리자가 되지는 않습니다(관리자:
`admin_emails`와 `trust_email_for`, 또는 `barycenter account set-role`). OpenID Connect 제공자에는
TOML 파일(`[[oidc]]`, `BARYCENTER_CONFIG`)이 필요한데, 이 compose 파일은 그 파일을 마운트하지
않습니다. 이 절차는 코드와 서버 문서를 바탕으로 정리한 것이며, 실제 GitHub OAuth App을 상대로
처음부터 끝까지 실행해 보지는 않았습니다.

클라이언트는 각 컴퓨터에서: `cosmea` 프로그램을 릴리스 파일로 받거나 소스에서 빌드해 `PATH`에 있는
폴더에 넣은 다음, `cosmea init`으로 컴퓨터를 로그인시키고, 첫 `runner.toml`을 쓰고, `cosmea doctor`를
실행합니다.

릴리스 파일로 한 줄에 설치하기(macOS 또는 Linux, arm64 또는 x64. 같은 줄로 업데이트도 됩니다):

    curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

[install.sh](install.sh)는 프리릴리스를 포함한 최신 릴리스를 `~/.local/bin/cosmea`로 설치합니다.
시스템과 CPU에 맞는 파일과 `SHA256SUMS`를 https로 내려받고, 파일을 `SHA256SUMS`에서 그 파일에 해당하는 줄과 대조하고,
그 폴더에 새 이름으로 쓴 다음 `cosmea` 위로 옮기고, `cosmea --version`을 실행합니다.
`COSMEA_VERSION`은 릴리스를(`0.1.1` 또는 `v0.1.1`), `COSMEA_INSTALL_DIR`은 다른 폴더(절대 경로)를
고릅니다. `... | COSMEA_VERSION=0.1.1 sh`처럼 `sh` 앞에 붙여 지정하세요. sudo를 쓰지 않고, 셸 시작 파일을
바꾸지 않으며(폴더가 `PATH`에 없으면 추가할 줄을 출력합니다), root로 실행하면 `COSMEA_INSTALL_DIR`이
지정된 경우에만 진행합니다. 최신 릴리스는 토큰 없이 GitHub API로 찾습니다. GitHub가 요청을
제한하면 `COSMEA_VERSION`을 지정하라고 안내합니다. 체크섬은 내려받은 파일이 끝까지 손상 없이
받아졌음을 보여 줍니다. `SHA256SUMS`는 파일과 같은 릴리스에서 오므로, 변조된 릴리스는 막지
못합니다. 실행하기 전에 스크립트를 읽어 볼 수 있습니다. 내려받고, 읽고, 실행하세요:

    curl -fsSLO https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh
    less install.sh
    sh install.sh

또는 같은 일을 직접 하려면: [Releases](https://github.com/bluelang1/cosmea/releases) 페이지의 최신 릴리스에서
시스템과 CPU에 맞는 파일을 고릅니다(`cosmea-darwin-arm64`: Apple silicon macOS,
`cosmea-darwin-x64`: Intel macOS, `cosmea-linux-arm64`와 `cosmea-linux-x64`: Linux, 정적 링크
프로그램). 그 파일과 `SHA256SUMS`를 한 폴더에 내려받고 그 폴더에서 검사합니다. 내 파일의 줄에
`OK`가 나와야 합니다:

    shasum -a 256 -c SHA256SUMS --ignore-missing    # macOS
    sha256sum -c SHA256SUMS --ignore-missing        # Linux

선택 사항이며 0.1.1 다음 릴리스부터 해당합니다(0.1.1에는 없습니다): 각 파일에는 서명된 빌드
출처 증명(attestation)이 있어, 그 파일을 이 저장소의 릴리스 워크플로가 빌드했음을 알려 줍니다.
GitHub CLI로 확인합니다:

    gh attestation verify cosmea-darwin-arm64 --repo bluelang1/cosmea

그런 다음 `cosmea`라는 이름으로 설치합니다(업데이트도 같은 명령입니다. 파일 이름은 내려받은 파일의 이름으로 바꾸고,
폴더는 `PATH`에 있는 다른 폴더를 써도 됩니다):

    mkdir -p ~/.local/bin
    cp cosmea-darwin-arm64 ~/.local/bin/cosmea.new && chmod +x ~/.local/bin/cosmea.new && mv ~/.local/bin/cosmea.new ~/.local/bin/cosmea

위처럼 같은 폴더에 새 이름으로 복사한 뒤 `mv`로 기존 파일 위에 옮기세요. macOS에서 기존 `cosmea`를
`cp`로 그 자리에서 덮어쓰자 시스템이 새 프로그램을 시작할 때 종료시킨 일이 있었습니다. macOS가
내려받은 파일의 실행을 거부하면 소스에서 빌드하세요.

소스에서 빌드:

    cargo build --release -p cosmea --locked
    cp target/release/cosmea ~/.local/bin/cosmea.new && mv ~/.local/bin/cosmea.new ~/.local/bin/cosmea

그다음 각 컴퓨터에서:

    cosmea init --server http://127.0.0.1:8787

`--server`는 이 컴퓨터(`localhost`, `127.0.0.1`, `::1`)가 아니면 https여야 합니다. `init`의 모든
단계와 옵션은 [client/README.md](client/README.md)(영어), "Setting a computer up"에 있습니다.
`cosmea status`, `cosmea doctor`, `cosmea runner status`, 러너를 서비스로 실행하는 방법도 그
문서에 있습니다("Checking the setup (`cosmea status` and `cosmea doctor`)", "Status", "Run as a
service").

다음 할 일: [첫 작업](guide/first-task.ko.md)을 맡겨 보세요.

## 에이전트 래퍼

[`plugins/`](plugins/README.md)(영어)에는 Claude Code 플러그인, Codex 플러그인, Gemini CLI 확장이
있습니다. 각각은 `cosmea mcp`를 시작하고 [`skill/`](skill/README.md)(영어)의 스킬을 제품에 줄
뿐입니다. `cosmea` 프로그램은 들어 있지 않으므로 위와 같이 설치해 `PATH`에 두어야 합니다.
Releases 페이지에는 래퍼와 스킬의 압축 파일도 있습니다(`cosmea-claude-plugin.tar.gz`,
`cosmea-codex-plugin.tar.gz`, `cosmea-gemini-plugin.tar.gz`, `cosmea-skill.tar.gz`). Claude Code
플러그인은 macOS에서 로컬 체크아웃으로부터 `cosmea init`을 통해 실제 제품에 직접 설치해, 작업을
올리고 리뷰하고 승인하는 데 사용해 보았습니다. Codex와 Gemini CLI 래퍼는 **실제 제품으로는 아직
시도하지 않았습니다**. 자동 검사: CI는 Claude Code 플러그인에
`claude plugin validate --strict`를 실행하고, 테스트는 `cosmea init`이 실행하는 명령을 실제 제품이 아닌 대역(stand-in)
프로그램을 상대로만 실행합니다(제품별로 어떤 명령인지: [plugins/README.md](plugins/README.md)(영어)).

Cosmea와 함께 AI 제공자의 제품을 쓰는 방식에는 해당 제공자의 약관이 적용됩니다. Cosmea의 어떤
부분도 계정이나 구독을 공유할 권한을 주지 않으며, 그것은 제공자의 약관이 정합니다.

## 보안 모델

워커는 내 컴퓨터의 호스트에서 직접(컨테이너 밖에서), 내 사용자 계정으로 실행되는 에이전트입니다. 러너는 실행마다 만드는
설정으로 워커를 제한합니다. Claude Code 자체의 권한 규칙과 샌드박스, 그리고 러너에게 묻는 도구 실행
전 훅(pre-tool hook)입니다. 이것들은 위험을 줄이지만 보장은 아닙니다. 내 컴퓨터에 있는 에이전트
CLI와 그 샌드박스의 기능에 의존합니다.

컨테이너 격리(워커마다 컨테이너 하나)는 코드에 있지만 **아직 쓸 수 없습니다**. 컨테이너 모드 러너는
릴리스된 워커 이미지가 있을 때만 작업을 가져가는데, 코드에 있는 릴리스 이미지 목록이 비어 있습니다.
워커 이미지(`client/worker-image/Dockerfile`)에는 서드파티 에이전트 CLI가 포함되므로 배포하지
않으며, 쓰려면 직접 빌드해야 합니다. 테스트와 개발용 스위치(`allow_unreleased_image = true`)를
켰을 때만 컨테이너 모드가 작업을 가져갑니다.

자세한 내용과 한계:
[client/README.md, "Security model and limits"](client/README.md#security-model-and-limits)(영어).
이 소프트웨어는 어떠한 보증도 없이 제공됩니다. [`LICENSE.md`](LICENSE.md)를 보세요.

## 알려진 한계

- 팀은 작업을 묶고 나누는 단위이지 접근 경계가 아닙니다. 한 서버의 모든 계정이 같은 팀을 보므로,
  같은 서버의 계정은 팀으로 서로 분리되지 않습니다.
- 일일 예산은 러너가 보고한 토큰 사용량을 셉니다. 서버는 보고된 숫자로 비용을 계산할 뿐, 사용량을
  따로 측정하지 않습니다.
- macOS 프로그램은 Apple의 공증(notarization)을 받지 않았습니다. 브라우저로 내려받은 파일은 macOS가
  격리(quarantine) 표시를 붙여 실행을 거부할 수 있습니다. 격리 속성을 지우거나
  (`xattr -d com.apple.quarantine <파일>`), `install.sh`로 설치하거나, 소스에서 빌드하세요.
- 번들을 풀 때는 한도가 있습니다. 헤더는 최대 64 KiB·64줄, 결과는 최대 커밋 1000개, 트리는 최대
  항목 200,000개와 파일 합계 `checkout_max_mb`(기본 1024 MiB)입니다. 한도를 넘는 번들은 거부됩니다.
- 돌려받은 결과의 AI 리뷰는 검사의 한 겹일 뿐 보장이 아닙니다. 보류된 결과는 리뷰 결과와 상관없이
  항상 사람의 결정을 기다립니다.
- 토큰이나 브라우저 세션이 더 이상 유효하지 않거나 계정이 정지·폐기되어도, 열려 있는 이벤트
  스트림은 서버가 닫을 때까지 최대 60초 동안 계속될 수 있습니다.
- 결과를 반영할 때 표시(marks), 허용 경로 검사, AI 리뷰는 기준(base)에서 결과의 마지막 커밋까지의
  변경만 봅니다. 그 사이의 커밋도 함께 반영되며, 이 커밋들은 경로 규칙과 비밀 정보 검사만 거칩니다.

## 라이선스, 폴더, 링크

FSL-1.1-ALv2에 따른 소스 공개(source-available)이며, `plugins/`와 `skill/`은 Apache License 2.0을
따릅니다. [`LICENSING.md`](LICENSING.md)와 아래 [라이선스](#라이선스) 절을 보세요.

| 폴더 | 내용 |
|---|---|
| `server/` | **Barycenter**, 보드 서버(Rust): [server/README.md](server/README.md)(영어) |
| `client/` | `cosmea`, 클라이언트 프로그램: 로그인, 설정, 러너, MCP 브리지: [client/README.md](client/README.md)(영어) |
| `store/` | 보드 저장소 라이브러리 |
| `skill/` | 사람이 쓰는 에이전트에게 보드에서 작업을 이끄는 법을 가르치는 스킬(목록에서 작업을 가져가 일하는 법이 아님) |
| `plugins/` | Claude Code, Codex, Gemini CLI용 래퍼 |

기여: [`CONTRIBUTING.md`](CONTRIBUTING.md)(영어). 보안 신고: [`SECURITY.md`](SECURITY.md)(영어).
릴리스 만들기: [`RELEASING.md`](RELEASING.md)(영어). 버전별 변경 사항:
[`CHANGELOG.md`](CHANGELOG.md)(영어).

# 참고: 러너 설정과 상태

아래 절들은 `cosmea runner`의 참고 자료입니다. 클라이언트의 전체 문서는
[client/README.md](client/README.md)(영어)입니다.

## 러너 설정

`cosmea runner run`은 자격 증명 옆의 `runner.toml`(또는 `--config`)을 읽습니다. 주석이 달린 전체
예시는 `client/src/runner/settings.rs` 맨 위에 있으며, 알 수 없는 키는 거부됩니다. 풀(pool) 키:

| 키 | 기본값 | 내용 |
|---|---|---|
| `workers` | `false` | 에이전트 워커를 실행할지 여부 |
| `pool_min` | `0` | 기다리는 작업이 없을 때 제품별로 열어 두는 워커 슬롯 수(열린 슬롯은 프로세스를 실행하지 않음) |
| `pool_max` | `1` | 제품별 동시 워커 최대 수. 1보다 크면 `work_dir`가 홈 디렉터리 안에 있어야 함 |
| `pool_grow_secs` | `30` | 작업이 기다리는 동안 슬롯을 하나 열고 다음을 열기까지의 간격(1-3600) |
| `pool_idle_secs` | `600` | `pool_min`을 넘는 유휴 슬롯은 이 시간이 지나면 닫힘(10-86400) |
| `limit_backoff_secs` | `900` | 제품이 언제까지인지 말하지 않고 사용량 한도를 보고했을 때 그 제품을 제공하지 않는 시간(60-86400) |

재시작, 자체 중지, 정리 키:

| 키 | 기본값 | 내용 |
|---|---|---|
| `self_stop_secs` | `60` | 리스 틱(lease tick)이 이 시간 동안 작업을 확인해 주지 않은 워커는 중지되고, 그 워커에 대해서는 더 이상 아무것도 쓰지 않음. 60-89: 서버의 90초 회수(rescue)보다 짧고 30초 틱 두 번 이상(다른 값은 시작 시 거부) |
| `tampered_keep_max` | `20` | 조사용으로 보관하는 변조된(tampered) 워크트리 최대 수. 가장 오래된 것부터 지움(0-1000) |
| `tampered_keep_days` | `7` | 이보다 오래된 변조 워크트리는 제거(1-365) |

실행 중에 git의 동작을 좌우하는 것이 바뀌면 그 워크트리는 변조된 것으로 봅니다. 러너는 아무것도
커밋하지 않고 그 옆에 `DO-NOT-OPEN.txt`를 남깁니다. 저장소의 git 설정이 자기 체크아웃 안의 파일을
포함하는 경우(`include.path = ../.gitconfig`), 실행 중에 그 파일을 고치거나 그 체크아웃을 내용이
다른 브랜치로 바꿔도 같은 결과가 됩니다.

각 러너는 `work_dir` 안의 자기 폴더 `r-<hash of server and account>`에서 일합니다. 시작할 때 이전
러너가 아직 맡고 있던 작업을 돌려주고(`runner restarted`), 끝난 작업(완료, 취소, 폐기)의 워크트리를
제거합니다. 브랜치는 그 head가 다른 (`agent/…`가 아닌) 브랜치나 원격 추적 브랜치에 있을 때만
삭제됩니다. 그렇지 않으면 작업의 유일한 사본으로 남겨 두고, 사람이 삭제할 때까지 `runner status`에
표시합니다.

`git`(또는 `fork`, 아래 `push_url` 참고) 작업 공간이 있는 작업. 러너는 그 저장소가 `[[remote]]` 항목의 `url`과 **정확히** 같을 때만
(허용 목록. 같은 원격을 다르게 적은 것은 인정하지 않음) 그 작업을 가져가며, 그 저장소의 로컬
체크아웃을 사용하는 일은 절대 없습니다:

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"  # https://, ssh:// 또는 user@host:path
name = "example-repo"        # 선택, 상태 표시용
push = true                  # 필수, 기본값 없음 (아래 참고)
products = ["claude"]        # 선택: 이 제품들만 이 저장소에서 작업
allow_internal = false       # 루프백, 링크 로컬, 메타데이터, IP 주소로 적은 호스트일 때만 true
commands = ["cargo test"]    # [[repositories]] 항목과 같은 권한 키
# push_url = "https://git.example.com/you/example-repo.git"  # 선택: 내 포크 (아래 참고)
```

같은 저장소를 두 항목에 적을 수 없습니다. 표기가 달라도(`.git` 유무, ssh와 https, 대소문자, 기본
포트) 마찬가지이며, 그런 설정으로는 러너가 시작하지 않습니다.

| 키 | 기본값 | 내용 |
|---|---|---|
| `git_timeout_secs` | `600` | fetch나 push 한 번의 최대 시간. 넘으면 그 프로세스 그룹을 종료(10-7200) |
| `mirror_max_mb` | `4096` | 미러가 가질 수 있는 최대 크기. 이를 넘길 fetch는 중지(1-1048576) |
| `mirror_keep_days` | `30` | 이 기간 동안 어떤 작업도 쓰지 않은(그리고 보관 중인 브랜치도 필요로 하지 않는) 미러는 제거(1-365) |
| `mirror_wait_secs` | `600` | 다른 작업이 쓰는 미러를 이보다 오래 기다린 작업은 반환됨(`mirror busy for too long`, 10-7200) |
| `checkout_max_mb` | `1024` | 파일 합계가 이보다 큰 기준 트리는 체크아웃하지 않음(`base tree refused …`). 서브모듈이 있거나 트리 밖으로 나가는 링크가 있는 트리도 거부(1-1048576) |
| `checkpoint_every_mins` | `10` | 이 분 수마다 최대 한 번 체크포인트를 push. 그보다 이른 호출에는 "too soon"으로 답함(1-1440) |
| `checkpoint_max` | `20` | 한 시도(attempt)가 저장할 수 있는 체크포인트 최대 수(0-200, 0: 없음) |

**`push = true`의 의미.** 에이전트의 작업이 저절로 이 컴퓨터를 떠납니다. 작업이 끝나면 러너는
에이전트가 쓴 내용을 커밋하고 그 커밋을 (새 `agent/…` 브랜치로) **사람이 보기
전에** 이 URL에 push합니다. 저장소가 공개라면 작업도 즉시 공개됩니다. push하기 전에 러너는 보낼 내용(추가된
줄과 추가된 파일 이름)에서 비밀처럼 보이는 것(액세스 토큰, 개인 키, `password = …` 형태의 값,
`.env` 파일)을 찾아보고, 걸리면 push하지 않고 `push withheld: possible secret in the work`로
작업을 반환합니다(로그에는 파일과 패턴 종류만 나오며 내용은 절대 나오지 않음). 이것은 안전망이지
보장이 아닙니다. `push = false`이면 커밋은 이 컴퓨터에 남고 무엇을 push할지는 사람이 정합니다.
모든 `[[remote]]`는 둘 중 하나를 명시해야 합니다.

**`push_url`의 의미.** 직접 push하지 않는 저장소에서 작업할 때 씁니다. `url`은 원본(upstream),
`push_url`은 그 저장소의 내 포크입니다. `push_url`이 있는 항목은 작업 공간이 `fork`이고 저장소가
그 `url`과 정확히 같은 작업만 맡고, 없는 항목은 `git` 작업을, `bundle = true`이면 번들 작업도
맡습니다. 러너는 `url`에서 fetch하고
`agent/…` 브랜치와 체크포인트는 `push_url`에만 push하며 `url`에는 절대 push하지 않습니다. 어디로
push할지는 작업에 적히지 않고 이 설정만 정합니다. 작업을 올린 계정의 러너만 그 작업을 가져갑니다.
작업의 결과에는 포크(`remote`), 브랜치, 커밋이 나오며, 커밋이 없으면 `remote`도 없습니다. 러너는
pull request를 절대 열지 않습니다. 그것은 사람이 합니다. `push_url`에는 `url`과 같은 규칙이
적용되고(`allow_internal`은 둘 다에 적용), `push = true`가 필요하며, `bundle = true`와 함께 쓸 수
없습니다. 표기가 다르더라도 `url`이나 다른 항목의 주소와 같은 저장소이면 안 됩니다.

설정하기 전에 알아 두세요.

- **비공개 저장소에 그보다 더 공개된 `push_url`을 절대 지정하지 마세요.** push는 원본의 이력을
  포함해 포크에 없는 모든 커밋을 보내며, 비밀 검사는 그 작업이 만든 내용만 봅니다. 러너는 둘 중
  어느 쪽이 공개인지 알 수 없습니다.
- 공개 포크에서는 사람이 보기 전에 작업이 공개됩니다. 공개 저장소에 `push = true`를 쓸 때와
  같습니다.
- 잘못된 `push_url`(포크가 아님, 쓰기 권한 없음)은 첫 push에서야 드러납니다. 그것이 체크포인트이면
  에이전트는 push되지 않았다는 답을 받고 계속 일합니다. 마지막 push에서 작업은
  `work could not be pushed`로 반환되고 브랜치는 이 컴퓨터에 남습니다.
- 원본보다 많이 뒤처진 포크로 하는 첫 push는 클 수 있어 `git_timeout_secs`에 걸릴 수 있습니다. 먼저
  포크를 최신 상태로 맞추세요.
- 같은 저장소임을 알아보는 경우는 포트와 관계없이 https 주소와 ssh 주소, `ssh.github.com`,
  `altssh.gitlab.com`, `altssh.bitbucket.org`, 그리고 Bitbucket Server https 주소의 `scm/` 유무입니다.
  그 밖의 다른 이름(`www.` 호스트, `~user` 경로, ssh 설정의 호스트 별칭, 호스트에서의 이름 변경)은
  알아내지 못합니다. 그런 이름을 `push_url`로 쓰지 마세요.

push 주소는 `git`이나 `fork` 작업을 가져올 때 기록됩니다. 설정이 더 이상 그 주소를 주지 않으면
(`push_url`을 추가, 변경, 삭제했거나 항목이 없어짐) 그 작업의 어떤 것도 push하지 않습니다.
브랜치는 이 컴퓨터에 남고 로그에 `nothing is pushed: the [[remote]] settings no longer give the push
address this task was claimed with; its branch stays on this computer`가 나옵니다. 0.1.5 이하의
클라이언트는 이 기록을 읽지 못합니다. 러너가 `git`이나 `fork` 작업을 맡고 있는 동안에는 그 버전으로
되돌리지 마세요. 그 버전은 `fork` 작업을 가져가지 않습니다.

**체크포인트와 이어서 하기.** `push = true`일 때 에이전트가 `checkpoint` 도구를 쓰면 러너는
워크트리를 현재 상태 그대로 커밋하고(작업 끝에 거치는 것과 같은 검사를 하는 커밋 단계), 보낼 모든 커밋에서 비밀을
찾아보고(보류된 커밋은 브랜치에서 빠짐), 작업 전용 `agent/…` 브랜치에 push한 뒤(fast-forward만,
강제 push는 하지 않음) 그 위치를 시도에 기록합니다. 에이전트는 계속 일합니다. 비밀처럼 보이는 것이
걸리거나 push가 실패하면 체크포인트는 이 컴퓨터에만 남고, 에이전트에게 그렇게 알립니다. 러너가
작업을 맡은 채 멈추거나(`runner stopping`, 사용량 한도, 시간 초과) 재시작하면, 이미 만들었지만 아직
원격에 없는 커밋을 push합니다(그때 새 커밋을 만들지는 않음). 나중에 같은 계정의 다른 러너가 그
작업을 가져가면, 보드의 `lastCheckpoint`(허용 목록의 정확한 URL, 끝이 여전히 보고된 커밋이고
기준을 포함하는 `agent/…` 브랜치)를 확인하고, 그 브랜치를 fetch한 뒤 거기서 자기 새 브랜치로
워크트리를 시작합니다. 브리프는 에이전트에게 이전 시도를 알려 주고 그 체크포인트 메모를 보드
데이터로 인용합니다. 대화는 이어지지 않습니다. `fork` 작업의 체크포인트는 포크에 있습니다. 다른
컴퓨터는 자기 항목의 `push_url`이 같을 때만 거기서 이어서 하고, 아니면 기준에서 시작합니다. `push = false`이거나 로컬 저장소이면
`checkpoint`는 시간과 메모만 기록합니다.

허용 목록의 URL을 다른 곳으로 보내게 만드는 이 컴퓨터의 git 설정(`url.<…>.insteadOf`,
`url.<…>.pushInsteadOf`, `remote.<that URL>.*`)이 있으면 러너는 fetch와 push를 거부합니다
(`git configuration rewrites the remote`. 로그에 그 설정과 파일이 나옴).

**자격 증명은 사용자 본인의 것이며 Cosmea 밖에서 설정합니다.** 러너의 git은 이 컴퓨터의 자격 증명
도우미(https: `git config --global credential.helper osxkeychain`, `libsecret`, `manager`,
`gh auth setup-git`, …)나 ssh 에이전트(ssh: `ssh-add`로 불러온 키, `~/.ssh/known_hosts`에 이미
있는 호스트)를 씁니다. 입력을 요청하는 일은 없습니다. 자격 증명이 없거나, 모르는 호스트 키이거나,
ssh 에이전트에 올라가 있지 않은 암호(passphrase) 걸린 키이면 fetch나 push가 바로 실패합니다(`workspace could not be prepared`
또는 `work could not be pushed`, 자세한 내용은 로컬 로그에만). 러너가 git을 실행하는 방식대로 먼저
직접 확인하세요.
`GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="ssh -oBatchMode=yes" git -c credential.interactive=false ls-remote <url>`
이 명령이 아무것도 묻지 않고 원격의 ref를 나열해야 합니다. 그리고 한 번은 버릴 브랜치로 이 접근 권한이
브랜치를 만들 수 있는지 확인하세요: `git push <url> HEAD:refs/heads/agent/cosmea-check`(나중에
`git push <url> :refs/heads/agent/cosmea-check`로 삭제). 비밀번호나 토큰이 들어간 URL은 시작할 때
거부되며, 접근에 관한 어떤 것도 보드로 보내지 않습니다. 호스트가 허용한다면 `agent/…` 브랜치를 만들
수 있고 그 이상은 못 하는 접근 권한을 쓰세요. git 2.40 이상이 필요합니다(더 낮으면 `git`과 `fork` 작업을
가져가지 않으며, 시작할 때 로그에 남음). `push_url`이 있는 항목은 ref 나열을 두 주소 모두로, 브랜치
만들기를 `push_url`로 확인하세요.

**먼저 읽을 파일.** 작업 본문에 `Read first: <path>` 줄을 넣어 그 작업의 저장소에 있는 파일 하나를
지정할 수 있습니다. 러너는 워커를 시작하기 전에 작업이 시작하는 커밋에 그 파일이 있는지 확인하고,
워커에게 먼저 읽으라고 알려 줍니다. 파일이 없으면 메모를 남기고 작업을 반환합니다.

`max_tasks` / `max_lifetime` 키는 없습니다. 모든 작업이 새 에이전트 프로세스를 받으므로 재사용되는
것이 없습니다. 러너는 시작할 때 (코어 수와 여유 메모리로 계산한) 권장 `pool_max`를 로그에 남기며,
설정을 스스로 바꾸지는 않습니다.

### 질문과 답변

워커의 `ask_question`은 보드에 실제 질문을 올립니다(기다리는 동안 작업은 막힘(blocked) 상태가 되며
리스는 유지됨). 워커는 자기 턴을 끝내지만 프로세스는 종료되지 않고 남으며, 답은 다음 메시지로 보드 데이터로
인용되어 전달됩니다.

| 키 | 기본값 | 내용 |
|---|---|---|
| `answer_wait_secs` | `3600` | 질문이 답을 기다리는 시간(60-86400, 보드의 범위. 질문의 타임아웃으로 전송). 지나면 보드가 작업을 반환함(`question_timed_out`). 기다리는 동안 워커는 풀 슬롯을 유지함. |
| `answer_wait_total_secs` | `answer_wait_secs`의 두 배 | 한 시도의 모든 대기(질문과 승인 요청)를 합친 시간(`answer_wait_secs`~604800). 넘으면 러너가 기다림을 멈추고 작업을 반환함. 기다리는 워커가 풀 슬롯을 차지하는 시간을 제한함. |
| `approval_requests_max` | `3` | 러너가 시도 하나당 올리는 승인 요청 수(0-5, 보드는 5까지 허용). 물어볼 수 있는 규칙에 따라 훅이 명령을 거부하면(예: 저장소가 나열하지 않은 명령) 러너는 그 명령을 그대로 보드에 올리고, 워커는 질문처럼 기다림. 승인되면 한 번 실행할 수 있음. `0`이면 끔. 승인할 수 없는 규칙(`never.*`), 도구 전체, `none` 작업 공간, 너무 길거나 비밀처럼 보이는 명령은 묻지 않음. 요청은 `answer_wait_secs` 동안 기다림. 해시 키는 러너 폴더에 보관하며(`*.approval-key`, 0600) 전송하지 않음. |

### 저장소가 없는 작업

작업 공간이 `none`인 작업(예: `research` 작업)은 저장소를 지정하지 않습니다. 러너는 `work_dir` 안
자기 폴더 아래의 빈 전용 디렉터리(0700)에서 그 작업을 처리합니다. 러너는 Claude Code를 파일 도구만으로
시작하며(`--tools Read,Edit,Write,Glob,Grep,TodoWrite`, 슬래시 명령과 CLAUDE.md 없음), 러너가 만드는
설정과 도구 실행 전 훅은 그 도구들을 그 디렉터리 안에서만 허용하고 모든 셸·웹 도구를 거부합니다.
이 작업에는 체크포인트도 git도 없습니다. 이 제한은 운영 체제가 아니라 Claude Code의 권한 설정과 훅이
강제합니다. [client/README.md, "Security model and limits"](client/README.md#security-model-and-limits)(영어)를
보세요. 거부된 호출은 입력 없이 기록됩니다. 결과는 텍스트입니다. 에이전트의 `submit` 요약이 결과의 한
줄(499자)이 되고, 더 길면 본문(8000자, 400줄)이 됩니다. 에이전트가 디렉터리에 남긴 파일은 업로드되지
않으며, 실행이 끝나면 디렉터리는 제거됩니다. 질문은 다른 작업과 똑같이 동작합니다.

| 키 | 기본값 | 내용 |
|---|---|---|
| `none_workspace` | `true` | 작업 공간이 `none`인 작업을 가져감. `false`: 여기서는 가져가지 않음 |

## 러너 상태

`cosmea runner status`는 풀과 워커별 항목 하나씩을 출력합니다. `cosmea runner status --json`은 JSON
객체 하나를 출력합니다(텍스트 필드에는 제어 문자가 없음):

- `running`(실행 중인 러너가 없으면 `false`이고 `server`만 있음), `pid`, `server`, `runner`,
  `account`, `startedAt`, `mode`(`starting`, `stream`, `polling`), `cursor`, `teams`,
  `wouldTake`(`team#n`), `lastChangeAt`, `presenceAt`;
- `notTaking`: 가져가지 않는 열린 작업(`[{task, reason, value, waitingOn}]`, 최대 500개. `reason`은
  `type_not_served` 같은 고정 코드. `value`와 `waitingOn`은 그 이유에 값이 있을 때만),
  `notTakingCount`: 그 전체 개수;
- `pool`: 워커가 꺼져 있으면 `null`, 아니면 `min`, `max`, `idle`, `busy`, `suggestedMax`,
  `suggestion`(근거), `limited`(`[{product, until, untilUnix}]`);
- `workers`: 열린 슬롯마다 객체 하나, `id`별: `state`(`idle`, `claiming`, `preparing`,
  `working`, `submitting`, `stopping`), `task`(`team#n` 또는 `null`), `since`, `product`,
  `branch`, `worktree`, `profile`(`{shell, commands, domains}` 또는 `null`), `refused`, `allowed`.
- `handedBack`과 `droppedAtStart`(시작할 때 `runner restarted`로 반환한 `team#n`, 그리고 이
  러너가 더 이상 맡고 있지 않아 로컬에서 버린 것), `cleanup`(`worktreesRemoved`,
  `branchesDeleted`, `branchesKept`, `tamperedRemoved`, `tampered`: 조사용으로 보관한
  `[{task, ageSecs}]`, `keptBranches`: `[{task, branch, ageSecs}]`, 오래된 순),
  `leaseFilesOtherTeams`(더 이상 지켜보지 않는 팀의 리스 파일의 `team#n`).
- `remotes`(`[{url, name, push, mirrorBytes, lastFetch, lastPush}]`, 뒤의 두 개는
  `{at, result}`이며 `result`는 `ok`, `ref missing`, `timed out`, `too large`, `failed`,
  `failed at pushUrl`(`push_url`에서 체크포인트를 가져오지 못함) 중 하나,
  또는 `null`. `push_url`이 있는 항목에는 `pushUrl`도 있음), `mirrorsRemoved`. 워커 상태에 `fetching`과 `pushing`이 추가됩니다.
- 워커별 `checkpoints`(`{count, lastAt, lastPushed}` 또는 `null`)와 `continuedFrom`(워크트리가
  시작한 체크포인트의 시도, 또는 `null`). 워커 상태에 `checkpoint`가 추가됩니다.
- 워커별 `question`(워커가 자기 질문의 답을 기다리는 동안 `{id, waitingSince, waitSecs}`, 아니면
  `null`). 워커 상태에 `waiting_answer`가 추가되며, 텍스트 출력에는 "waiting for the answer to
  question N since …"가 나옵니다.
- 워커별 `workspace`(실행이 준비한 뒤에는 `local`, `git`, `fork`, `none`, 그 전에는 없음). `none`이면
  `branch`는 `null`, `worktree`는 전용 디렉터리, `profile.shell`은 `false`이며, 텍스트 출력에는
  "workspace none: empty private directory … (no repository, no shell)"이 나옵니다.

## 라이선스

어떤 경로에 어떤 라이선스가 적용되는지는 [`LICENSING.md`](LICENSING.md)에 적혀 있습니다. 요약하면
`plugins/`와 `skill/`은 Apache License 2.0([`plugins/LICENSE`](plugins/LICENSE))을, 그 밖의 모든
것은 Functional Source License, Version 1.1, ALv2 Future License(FSL-1.1-ALv2,
[`LICENSE.md`](LICENSE.md))를 따릅니다. 서드파티 구성 요소는 각자의 라이선스를 유지합니다:
[`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).

이 절의 나머지는 참고용일 뿐입니다. 아무 권리도 부여하지 않으며 어떤 라이선스의 일부도 아닙니다.
조건은 `LICENSE.md`와 `plugins/LICENSE`에 있는 것뿐입니다. 그곳에서 명시적으로 부여하지 않은 것은
모두 유보됩니다. 아래 인용은 `LICENSE.md`에서 가져온 것이며, 영어 원문 그대로 둡니다.

> A Permitted Purpose is any purpose other than a Competing Use. A Competing Use
> means making the Software available to others in a commercial product or
> service that:
>
> 1. substitutes for the Software;
>
> 2. substitutes for any other product or service we offer using the Software
>    that exists as of the date we make the Software available; or
>
> 3. offers the same or substantially similar functionality as the Software.
>
> Permitted Purposes specifically include using the Software:
>
> 1. for your internal use and access;
>
> 2. for non-commercial education;
>
> 3. for non-commercial research; and
>
> 4. in connection with professional services that you provide to a licensee
>    using the Software in accordance with these Terms and Conditions.

> We hereby irrevocably grant you an additional license to use the Software under
> the Apache License, Version 2.0 that is effective on the second anniversary of
> the date we make the Software available.

두 라이선스 모두 프로젝트의 이름이나 로고에 대한 권리를 부여하지 않습니다:
[`TRADEMARKS.md`](TRADEMARKS.md)를 보세요. 기여: [`CONTRIBUTING.md`](CONTRIBUTING.md)(영어).
보안 신고: [`SECURITY.md`](SECURITY.md)(영어).

