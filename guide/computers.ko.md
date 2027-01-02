# 내 컴퓨터

[English](computers.md) | 한국어 | [日本語](computers.ja.md)

> 기준 문서는 영어 [computers.md](computers.md)입니다. 이 번역은 영어판보다 늦게 갱신될 수 있습니다.

이 페이지를 읽고 나면 Cosmea를 쓸 컴퓨터를 설정하고, 정상인지 확인하고, 자주 바꾸는 설정을 바꾸고,
업데이트할 수 있습니다.

macOS와 Linux를 다룹니다. 전체 참고 자료는 [client/README.md](../client/README.md)(영어)입니다.

## 컴퓨터에 필요한 것

- `PATH`에 있는 폴더에 설치된 `cosmea` 프로그램.
- 보드 서버의 주소와, 그 서버가 받아들이는 계정.
- 워커를 제공하려면: 설치하고 로그인한 Claude Code 2.1.302 이상. 작업 공간이 `git`이나 `fork`인
  작업에는 git 2.40 이상도 필요합니다.

작업을 이끌기만 하는 컴퓨터에는 워커도 설정 파일도 필요 없습니다.

## 프로그램 설치하기

    curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

최신 릴리스를 `~/.local/bin/cosmea`에 설치합니다. 그 폴더가 `PATH`에 없으면 스크립트가 셸 시작 파일에
추가할 줄을 출력합니다. 다른 설치 방법과, 실행하기 전에 스크립트를 읽어 보는 방법은
[README](../README.ko.md#빠른-시작)에 있습니다.

확인하세요:

    cosmea --version

## 컴퓨터 설정하기

1. Cosmea 저장소의 사본을 받습니다. Claude Code용 플러그인을 이 폴더에서 설치하므로 먼저
   필요합니다:

       git clone https://github.com/bluelang1/cosmea /home/you/src/cosmea
       chmod -R go-w /home/you/src/cosmea

   두 번째 줄은 나만 이 폴더를 바꿀 수 있게 합니다. 그렇지 않으면 `init`이 폴더를 거부합니다.
2. 보드 주소와 그 폴더의 절대 경로를 넣어 `init`을 실행합니다:

       cosmea init --server https://board.example.com --wrappers /home/you/src/cosmea

주소는 `https://`로 시작해야 합니다. 평문 `http://`는 `http://127.0.0.1:8787`처럼 같은 컴퓨터에 있는
서버일 때만 쓸 수 있습니다.

`init`은 질문을 하고 단계마다 한 줄씩 출력합니다. 언제든 다시 실행할 수 있습니다. 이미 끝난 일은
건너뜁니다.

| 단계 | 묻는 것 또는 하는 일 | 답 |
|---|---|---|
| `sign_in` | 코드를 보여 주고 브라우저를 엽니다. 거기서 로그인하고, 코드를 입력하고, **Approve**(승인)를 누릅니다. | 직접 시작한 로그인만 승인하세요. |
| `workers` | 이 컴퓨터가 에이전트 워커를 제공할까요? | 여기서 작업을 수행하게 하려면 `y`. Enter는 아니요입니다. |
| `products` | 어떤 제품을 쓸까요? | Enter를 누르세요. 현재 워커가 될 수 있는 것은 `claude`뿐입니다. |
| `teams` | 이 컴퓨터가 어느 팀의 작업을 가져갈까요? | 팀 이름. 예: `example-team`. 새 서버에는 아직 팀 목록이 없습니다. 쓰고 싶은 이름을 입력하세요. |
| `types` | 어떤 유형의 작업을 가져갈까요? | 예: `implement, test, research`. 다른 유형은 가져가지 않습니다. |
| `pool` | 워커를 동시에 몇 개까지 실행할까요? | Enter를 누르면 권장 숫자를 씁니다. |
| `repository` | 워커가 어느 저장소에서 일해도 되고, 그 이름은 무엇이며, 거기서 어떤 명령을 실행해도 될까요? | git 체크아웃의 절대 경로. 예: `/home/you/src/example-repo`. 그다음 이름을 입력하거나, 폴더 이름을 쓰려면 Enter. 그다음 `cargo test` 같은 명령을 한 줄에 하나씩 입력하고, 끝내려면 Enter. |
| `settings` | `~/.config/cosmea/runner.toml`을 쓰고 보여 줍니다. | — |
| `claude_code`, `codex`, `gemini` | cosmea를 이 제품에 연결할까요? | [Claude Code 연결하기](#claude-code-연결하기)를 보세요. |
| `service` | 러너를 지금, 그리고 로그인할 때마다 시작할까요? | 워커를 제공하는 컴퓨터이면 `y`. |
| `doctor` | 설정을 점검합니다. | — |

**나중에 저장소를 추가하려면** `init`을 다시 실행하세요. 워커를 제공하는 `runner.toml`이 이미 있으면
위 설정 질문 중 저장소만 묻습니다. 추가할 항목을 보여 주고, 승낙한 경우에만 파일 맨 끝에 추가합니다.
파일의 다른 부분은 바뀌지 않습니다. 그다음 러너를 다시 시작하세요. 러너는 시작할 때만 설정을 읽기
때문입니다. 서비스이면 `cosmea runner service install`을 이전과 같은 옵션으로 다시 실행합니다.

그 밖의 것을 바꾸려면 파일을 편집하세요. 일부 명령에 필요한 `network`와 `read`는 `init`이 묻지
않습니다. [자주 바꾸는 설정](#자주-바꾸는-설정)을 보세요.

설정에 저장소가 적히기 전까지 러너는 작업 공간이 `none`인 작업만 가져갑니다.

아무것도 하지 않고 모든 단계를 보기만 하려면 `--dry-run`을 붙이세요. 아무것도 묻지 않습니다.

### Claude Code 연결하기

플러그인은 Claude Code에 보드의 도구와, 그 도구를 설명하는 스킬을 줍니다.

1. `claude_code` 단계에서 예라고 답합니다. `init`이 `--wrappers`로 준 폴더에서 플러그인을 설치합니다.
2. Claude Code를 다시 시작합니다.
3. "Cosmea 보드에서 나는 누구야?"라고 물어봅니다. 계정과 이 컴퓨터의 이름으로 답해야 합니다.

`--wrappers`가 없으면 `init`은 이 단계를 건너뜁니다. 나중에 해도 됩니다:
`cosmea init --wrappers /home/you/src/cosmea`.

`init`은 Codex와 Gemini CLI도 연결할 수 있습니다. 이 둘을 실제 제품으로 시도해 본 사람은 아직
없습니다. [plugins/README.md](../plugins/README.md)(영어)를 보세요.

### 프로그램의 폴더가 거부될 때 (Homebrew)

Cosmea는 컴퓨터의 다른 사용자가 바꿀 수 있는 폴더에 있는 프로그램을 신뢰하지 않습니다. Apple silicon
Mac에서 Homebrew는 `/opt/homebrew/bin`을 `admin` 그룹이 쓸 수 있게 만듭니다. 그래서 Homebrew로 설치한
`claude`나 `git` 때문에 다음과 같은 일이 생길 수 있습니다:

- `cosmea init`이 `claude_code` 단계를 건너뜁니다:

      /opt/homebrew/bin/claude was not started: the group of /opt/homebrew/bin can change it (run `chmod g-w '/opt/homebrew/bin'` to close it)

- `cosmea runner service install`이 멈춥니다:

      the folder of git /opt/homebrew/bin: /opt/homebrew/bin can be written by other users (mode 775); run `chmod go-w` on it and try again

다른 사용자의 쓰기 권한을 없애고 명령을 다시 실행하세요:

    chmod go-w /opt/homebrew/bin

메시지에 다른 폴더가 나오면 그 폴더를 쓰세요. 또는 나만 바꿀 수 있는 폴더에 프로그램을 설치하세요.

## 상태가 정상인지 확인하기

두 명령이 도움이 됩니다. 둘 다 아무것도 바꾸지 않습니다.

### `cosmea status`

러너가 지금 하는 일을 보여 줍니다. 출력 예시(줄임):

    version:    0.1.6 (accepted)
    server:     https://board.example.com
    runner:     laptop (pid 4242, account ada)
    following:  stream (cursor 1711)
    teams:      ["example-team"]
    would take: []
    pool:       0 busy, 0 idle (pool_min 0, pool_max 1; suggested pool_max 1)
    worker:     none open (no task waiting)

- `following: stream`은 러너가 변경 사항을 바로 받는다는 뜻입니다. `polling`은 몇 초마다 서버에
  묻는다는 뜻입니다. 둘 다 정상적으로 동작합니다.
- `would take`는 이 러너가 가져갈 만한 열린 작업의 목록입니다.
- `kept:` 줄에는 어떤 작업물의 유일한 사본이 있는 브랜치가 나옵니다. 머지하거나 git으로 삭제하세요.
- 실행 중인 러너가 없으면 명령이 그렇다고 알려 줍니다.

### `cosmea doctor`

설정을 점검하고 점검마다 한 줄씩 출력합니다. 출력 예시(줄임):

    cosmea 0.1.6, server: https://board.example.com
    ok       signed_in       signed in to https://board.example.com
    ok       version         cosmea 0.1.6 (the server sets no minimum)
    ok       settings        /home/you/.config/cosmea/runner.toml is valid
    note     product_codex   not found
    skipped  container       not asked for ([isolation] mode is "host")
    no required check failed

| 줄의 시작 | 뜻 |
|---|---|
| `ok` | 정상입니다. |
| `note` | 참고용입니다. 아무것도 하지 않아도 됩니다. |
| `skipped` | 여기에는 해당하지 않는 점검입니다. |
| `FAILED` | 조치가 필요합니다. 아래 줄이 `fix:`로 시작하고 무엇을 해야 하는지 알려 줍니다. |

`FAILED` 줄은 위에서 아래로 읽고, 첫 번째 것부터 고치세요. 뒤의 것은 앞의 것 때문에 생겼을 수
있습니다.

## 러너를 서비스로 실행하기

서비스로 실행하면 러너는 컴퓨터에 로그인할 때 시작하고, 비정상 종료된 뒤에도 다시 시작합니다.

    cosmea runner service install
    cosmea runner service status
    cosmea runner service uninstall

- 터미널에서 실행 중인 러너가 있으면 먼저 `cosmea runner stop`으로 멈추세요. 서버마다 러너는 하나만
  실행할 수 있습니다.
- `runner.toml`을 바꾼 뒤와 `cosmea`를 업데이트한 뒤에는 `install`을 다시 실행하세요. 러너가 다시
  시작됩니다. 이때 진행 중인 작업을 먼저 반환하므로, 그 전에 `cosmea status`를 확인하세요.
- `status`는 로그가 어디 있는지 출력합니다.
- 서비스는 셸의 변수를 받지 않습니다. 서비스는 `install`이 `PATH:` 뒤에 출력하는 폴더에서 프로그램을
  찾습니다. 워커가 쓰는 명령이 다른 폴더에 있으면 `--path-dir`로 추가하세요:
  `cosmea runner service install --path-dir /home/you/.cargo/bin`.
- **`install`을 실행할 때마다 같은 `--path-dir` 옵션을 모두 주세요.** `install`은 서비스를 처음부터
  다시 쓰므로, 빠뜨린 폴더는 사라집니다.
- `install`이 폴더를 거부하면
  [프로그램의 폴더가 거부될 때](#프로그램의-폴더가-거부될-때-homebrew)를 보세요.
- Linux에서 서비스는 로그인해 있는 동안에만 실행됩니다. `loginctl enable-linger`로 바꿀 수 있습니다.

서비스 없이 실행하려면 `cosmea runner run`을 쓰세요. Ctrl-C를 누를 때까지 터미널에서 실행됩니다.

## 자주 바꾸는 설정

설정은 `~/.config/cosmea/runner.toml`에 있습니다. 바꾼 뒤에는:

1. 러너를 다시 시작합니다. 서비스이면 전과 같은 `--path-dir` 옵션으로 `cosmea runner service install`을
   다시 실행합니다.
2. `cosmea doctor`를 실행합니다. 파일에 잘못이 있으면 `settings` 줄에 나옵니다.

간단한 설정은 파일 맨 위, `[`로 시작하는 첫 줄보다 앞에 두세요.

### 워커, 팀, 유형

```toml
teams = ["example-team"]
types = ["implement", "test", "research"]
workers = true
pool_max = 2                  # at most this many workers at once
```

`cosmea doctor`가 `pool_max`에 쓸 숫자를 권장해 줍니다. 컴퓨터의 여유가 다하기 전에 Claude 요금제의
사용량 한도에 먼저 닿는 일이 많습니다.

### 이 컴퓨터에 있는 저장소 (`local` 작업)

```toml
[[repositories]]
name = "example-repo"                       # tasks use this name
path = "/home/you/src/example-repo"         # never sent to the server
commands = ["cargo test", "cargo build"]    # what a worker may run
network = ["index.crates.io", "static.crates.io"]  # what these commands may reach
read = ["~/.cargo", "~/.rustup"]            # what they may read in your home folder
```

- `commands`가 없으면 워커는 셸을 전혀 쓸 수 없습니다.
- 명령은 프로그램과 그 뒤의 단어들로 적으세요. `bash`, `python`, `git`이나 단독으로 쓴 `npm`처럼
  범위가 넓은 항목은 거부됩니다.
- `network`가 없으면 명령은 어떤 주소에도 접속하지 못합니다.
- `read`가 없으면 명령은 홈 폴더에서 작업의 워크트리 말고는 아무것도 읽지 못합니다.

### git 호스트에 있는 저장소 (`git` 작업)

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"
push = true                   # you must write true or false
commands = ["cargo test"]
```

- 작업의 `repository`가 이 `url`과 정확히 같아야 합니다.
- `push = true`이면 러너는 **사람이 보기 전에** 작업물을 새 `agent/…` 브랜치에 push합니다.
- `push = false`이면 작업물은 이 컴퓨터에 남습니다.
- `network`와 `read`는 `[[repositories]]`에서와 똑같이 동작합니다.

### 저장소의 내 포크 (`fork` 작업)

```toml
[[remote]]
url = "https://git.example.com/example-org/example-repo.git"      # the original
push = true
push_url = "https://git.example.com/ada/example-repo.git"         # your fork
```

- 러너는 `url`에서 fetch하고 `push_url`에만 push합니다.
- `push_url`이 있는 항목은 `fork` 작업만 가져갑니다. 없는 항목은 `fork` 작업을 가져가지 않습니다. 같은
  저장소를 두 항목에 적을 수 없습니다.
- **`url`보다 더 공개된 `push_url`을 절대 쓰지 마세요.** push는 원본의 이력도 보냅니다. 러너는 어느
  쪽이 공개인지 알 수 없습니다.

### git 호스트 접근 권한

러너는 이 컴퓨터에서 git이 이미 가진 접근 권한을 씁니다. 비밀번호를 묻는 일은 절대 없습니다. 자신의
주소로 시험해 보세요. 브랜치 목록이 나오고 아무것도 묻지 않아야 합니다:

    GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="ssh -oBatchMode=yes" git -c credential.interactive=false ls-remote https://git.example.com/example-org/example-repo.git

`https`이면 git 자격 증명 도우미를 설정하세요. `ssh`이면 키가 ssh 에이전트에 있어야 하고, 이미 알려진
호스트여야 합니다. `cosmea`는 셸의 ssh 에이전트 주소(`SSH_AUTH_SOCK`)를 서비스에 넘기지 않으므로,
서비스에서는 `https`가 더 간단합니다.

주소에 비밀번호나 토큰을 절대 넣지 마세요. 그런 설정이 있으면 러너가 시작하지 않습니다.

### 비밀 검사가 하는 일

러너는 push하기 전에 작업물에서 비밀처럼 보이는 것을 찾습니다. 개인 키, 잘 알려진 머리글자로 시작하는
토큰, 키처럼 보이는 값이 든 `password = …` 같은 줄, `.env` 같은 파일 이름을 찾아냅니다. 하나라도
찾으면 push하지 않습니다.

이 검사는 보장이 아닙니다:

- 평범한 비밀번호, 내부 호스트 이름, 그 밖의 비공개 글은 찾지 못합니다.
- 바이너리 파일은 이름만 보고 판단합니다.
- 작업이 만든 내용만 봅니다. push가 함께 보낼 수 있는 이전 이력은 보지 않습니다.

### 작업별 한도

```toml
max_cost_per_task = 5.0       # dollars. Keep this line above the first [ line.

[prices."claude-example-1"]   # dollars per million tokens. Use your model's name and prices.
input = 1.0
output = 5.0
cache_read = 0.1
cache_write = 1.25
```

Cosmea는 가격을 전혀 모릅니다. 비용 한도를 쓰려면 Claude Code가 쓸 수 있는 **모든** 모델의 가격을
추가하세요. 그렇지 않으면 작업이 `no price for the model`(모델의 가격이 없음)로 반환됩니다. 대신
`max_tokens_per_task`를 쓸 수 있습니다. 모든 종류의 토큰을 세므로, 실제 작업 하나에 백만 개가 넘게
필요할 수 있습니다.

모든 설정은 [client/README.md](../client/README.md#the-runner)(영어)와
[README](../README.ko.md#러너-설정)에 설명되어 있습니다.

## 새 버전으로 업데이트하기

1. [변경 기록](../CHANGELOG.md)(영어)에서 새 버전의 "Upgrading"을 읽습니다. 서버와 프로그램을 함께
   업데이트해야 하는 버전이 있습니다. 0.1.6처럼 데이터베이스 마이그레이션이 필요한 버전도 있습니다.
   마이그레이션은 서버 운영자의 일이며, 새 서버가 시작하기 전에 실행합니다. 내 컴퓨터에는
   마이그레이션할 것이 없습니다.
2. 실행 중인 워커가 없을 때까지 기다립니다(`cosmea status`).
3. 프로그램을 업데이트합니다:

       curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh

4. 러너를 다시 시작합니다. 실행 중인 러너는 아직 이전 버전입니다. 서비스이면 전과 같은 `--path-dir`
   옵션으로 다음을 실행합니다:

       cosmea runner service install

5. 플러그인을 업데이트하고 Claude Code를 다시 시작합니다:

       git -C /home/you/src/cosmea pull
       claude plugin marketplace update cosmea
       claude plugin update cosmea@cosmea

6. `cosmea doctor`를 실행합니다.

플러그인과 프로그램은 버전의 앞 두 숫자가 같아야 합니다. 플러그인 0.1.4는 프로그램 0.1.6과는 함께
동작하지만 0.2.0과는 동작하지 않습니다.

**되돌리기:** 러너가 `git`이나 `fork` 작업을 맡고 있는 동안에는 0.1.6에서 0.1.5 이하로 되돌리지
마세요. 이전 러너는 그 작업의 폴더를 읽지 못하므로 작업을 보드에 돌려주지 못합니다.

## 도움말의 언어

`cosmea --help`는 영어, 한국어, 일본어로 볼 수 있습니다. 시스템의 언어를 따릅니다. 직접 고르려면
`COSMEA_LANG`을 `en`, `ko`, `ja` 중 하나로 지정하세요:

    COSMEA_LANG=ko cosmea --help

`cosmea doctor`, `cosmea status`, `cosmea runner status`의 설명도 같은 언어로 나옵니다. 줄 맨 앞의
이름, `ok`나 `FAILED` 같은 단어, `--json`은 영어 그대로입니다. 오류와 로그처럼 프로그램이 출력하는
그 밖의 모든 것도 영어입니다. 이 안내서의 출력 예시는 영어이지만, 화면에서는 설명 부분이 한국어로
나옵니다.

## 보드에서 컴퓨터 빼기

1. `cosmea runner service uninstall`은 러너를 멈추고 서비스와 로그를 제거합니다.
2. `cosmea logout`은 서버에서 이 컴퓨터를 제거하고 로그인 정보를 삭제합니다.

컴퓨터가 더 이상 내게 없다면 브라우저에서 보드 주소를 열고 로그인한 뒤, **Computers**를 열고 그 이름
옆의 **Remove…**(제거)를 누르세요. 그 컴퓨터의 로그인은 즉시 동작을 멈춥니다.

## 다음

- [다른 사람과 함께 쓰기](with-others.ko.md)
- [문제 해결](troubleshooting.ko.md)
- [클라이언트 전체 참고 자료](../client/README.md)(영어)
