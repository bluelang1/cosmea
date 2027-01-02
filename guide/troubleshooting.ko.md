# 문제 해결

[English](troubleshooting.md) | 한국어 | [日本語](troubleshooting.ja.md)

> 기준 문서는 영어 [troubleshooting.md](troubleshooting.md)입니다. 이 번역은 영어판보다 늦게 갱신될 수
> 있습니다.

이 페이지를 읽고 나면 눈에 보이는 증상에서 원인과 해야 할 일을 찾을 수 있습니다.

먼저 이 두 명령을 실행하세요. 아무것도 바꾸지 않습니다.

    cosmea doctor
    cosmea status

`cosmea doctor`가 `FAILED`로 시작하는 줄을 출력하면 그 `fix:` 줄이 말하는 대로 하세요. 그다음 다시
확인하세요.

## 아무도 작업을 가져가지 않을 때

작업이 계속 `open`입니다. 다음 순서로 확인하세요:

1. **러너가 실행 중인가요?** `cosmea status`에 `runner:` 줄이 나와야 합니다. 나오지 않으면
   `cosmea runner run`이나 `cosmea runner service install`로 시작하세요.
2. **워커가 켜져 있나요?** 상태에 `workers: off`가 나오면 러너는 지켜보기만 합니다. `runner.toml`에
   `workers = true`를 넣고 러너를 다시 시작하세요.
3. **빈 슬롯이 있나요?** `pool:` 줄에 일하고 있는 워커 수가 나옵니다. 작업은 슬롯이 빌 때까지
   기다립니다.
4. **Claude가 사용량 한도에 닿았나요?** 그러면 상태에 `claude is at its usage limit until …`가 나옵니다.
   그 시각이 지나면 러너가 알아서 계속합니다.
5. **조금 전에 실패했나요?** 작업을 반환한 뒤 같은 러너는 약 10분을 기다렸다가 그 작업을 다시
   시도합니다.
6. **러너가 이 작업을 가져가려고 하나요?** 상태의 `would take:`에 러너가 가져갈 만한 작업이 나옵니다.
   내 작업이 없으면 `not taking:`에 이유가 나옵니다.

### 러너에게 이유 묻기

`cosmea status`는 러너가 가져가지 않는 열린 작업을 이유와 함께 보여 줍니다:

    not taking: example-team#12: 이 러너는 유형이 other인 작업을 받지 않습니다

최대 20개까지 보여 주고, 더 있으면 몇 개인지 알려 줍니다. `cosmea status --json`에도 500개까지 나옵니다.
아래 표는 영어 문구로 되어 있습니다. `COSMEA_LANG=en cosmea status`로 실행하면 영어로 나옵니다.

원격을 거부하는 이유처럼 더 자세한 내용은 `-v`를 붙여 러너의 로그에서 확인하세요. 이 작업을 할 때는 실행
중인 워커가 없어야 합니다.

1. 러너를 멈춥니다: `cosmea runner stop`
2. 터미널에서 시작합니다: `cosmea runner run -v`
3. `not taking example-team#12: …` 줄을 찾습니다.
4. Ctrl-C를 누르고 서비스를 다시 시작합니다: `cosmea runner service install`. 전과 같은 `--path-dir`
   옵션을 주세요. 빠뜨린 폴더는 사라집니다.

| 러너의 말 | 해야 할 일 |
|---|---|
| `type other is not served here` | 작업에 `runner.toml`의 `types`에 있는 유형을 지정하거나, 이 유형을 거기에 추가하세요 |
| `its workspace is local but it names no repository; …` | 작업에 저장소를 적거나, 작업 공간 `none`을 쓰세요 |
| `repository … is not on this computer` | `[[repositories]]` 항목을 추가하거나, 작업에 적힌 이름을 고치세요. `path`는 git 체크아웃이어야 합니다. |
| `a git workspace for …, which is not a [[remote]] of this runner's settings (exact URL)` | 작업의 `repository`와 설정의 `url`을 정확히 같게 만드세요 |
| `a git workspace for …, whose [[remote]] entry has a push_url: it serves fork workspaces only` | 작업 공간 `fork`를 쓰세요 |
| `a fork workspace for …, whose [[remote]] entry has no push_url: it serves git workspaces only` | 내 포크를 `push_url`로 추가하거나, 작업 공간 `git`을 쓰세요 |
| `a fork workspace for …, which is not the url of a [[remote]] of this runner's settings (exact URL)` | 작업의 `repository`는 어느 항목의 `url`과 정확히 같아야 합니다. 내 포크가 아니라 원본의 주소입니다. |
| `a none workspace that names a repository is refused` | `repository`를 빼거나, 저장소를 쓰는 작업 공간으로 작업을 다시 올리세요 |
| `it waits on #4` | 먼저 작업 4가 완료되거나 취소되어야 합니다 |
| `it is claimed, not open` | 다른 러너가 맡고 있습니다 |
| `own-tasks-only: another account issued it …` | 이 컴퓨터는 다른 계정의 작업을 가져가지 않습니다. [다른 사람과 함께 쓰기](with-others.ko.md#다른-계정의-작업-가져가기)를 보세요. |
| `another account issued it: its base is not stored on the board yet (baseReady false)` | 작업을 올린 계정의 러너가 아직 파일을 보내지 않았습니다 |
| `git on this computer is older than 2.40 (needed for git and fork workspaces)` | git을 업데이트하세요 |

내 작업에 대한 줄이 없으면 그 팀이 `runner.toml`의 `teams`에 있는지 확인하세요. 러너는 이 팀들만
봅니다. `discarded` 작업도 러너에게 주어지지 않습니다.
[결과 리뷰하기](reviewing.ko.md#시도가-잘못되었을-때)를 보세요.

## 작업이 반환되었을 때

러너가 작업을 돌려주었고, 작업은 다시 `open`입니다. 러너는 보드에 메모를 올립니다:

    The runner released this task: work could not be pushed.

에이전트에게 "example-team#12는 왜 반환됐어?"라고 물어보세요. 자세한 내용은 일을 한 컴퓨터의 로그에만
있습니다. [로그가 있는 곳](#로그가-있는-곳)을 보세요.

"실패로 셈"은 보드가 작업의 실패로 센다는 뜻입니다. 작업에 다르게 정해 두지 않았다면, 실패가 3번 쌓인
작업은 `discarded`가 됩니다.

### 작업을 시작할 때

| 메모의 이유 | 흔한 원인 | 해야 할 일 | 실패로 셈 |
|---|---|---|---|
| `workspace could not be prepared` | 원격을 fetch할 수 없었거나, `Read first` 줄이나 그 파일이 받아들여지지 않았습니다. `Read first`이면 어떤 규칙을 어겼는지 메모에 나옵니다. | [git 호스트 접근 권한](computers.ko.md#git-호스트-접근-권한)에 나온 대로 접근을 시험하세요. 파일을 커밋하거나 줄을 고치세요. | 아니요 |
| `base ref not found on the remote` | `baseRef`의 브랜치가 원격에 없거나, `baseRef`에 태그를 짧은 이름으로 썼습니다 | 브랜치를 push하거나 `baseRef`를 바꾸세요. 태그는 `refs/tags/v1.2`처럼 전체 이름으로 쓰세요. | 예 |
| `base tree refused (too large, submodules or links leaving it)` | 저장소가 1024 MiB를 넘거나, 서브모듈이 있거나, 저장소 밖을 가리키는 링크가 있습니다 | 크기만 문제라면 `checkout_max_mb`를 올리세요 | 예 |
| `repository uses git filters (not supported yet)` | 저장소가 Git LFS 같은 git 필터를 씁니다 | 이런 저장소는 지금 쓸 수 없습니다 | 아니요 |
| `git configuration rewrites the remote` | git 설정이 이 주소를 다른 곳으로 보냅니다(`insteadOf` 등) | 로그를 읽으세요. 어떤 설정과 파일인지 나옵니다. | 아니요 |
| `mirror busy for too long` | 다른 작업이 같은 원격의 러너 사본을 10분 넘게 썼습니다 | 할 일이 없습니다. 작업은 다시 시도됩니다. | 아니요 |
| `worker could not start` | Claude Code가 시작되지 않았습니다 | `cosmea doctor`를 실행해 `product_claude` 줄을 읽고, 로그를 읽으세요 | 아니요 |

### 작업하는 동안

| 메모의 이유 | 흔한 원인 | 해야 할 일 | 실패로 셈 |
|---|---|---|---|
| `worker crashed`, `worker turn failed`, `worker output unreadable` | Claude Code가 오류로 끝났습니다 | 로그를 읽으세요. 다시 일어나면 작업을 더 작게 만드세요. | 예 |
| `worker timed out` | 한 턴이 `turn_timeout_secs`(30분)보다 오래 걸렸거나, 워커가 `worker_idle_secs`(15분) 동안 아무것도 출력하지 않았습니다 | 작업을 더 작게 만들거나 설정값을 올리세요 | 예 |
| `budget exceeded` | 시도가 토큰이나 비용 한도를 넘었습니다. 어떤 한도인지 메모에 숫자와 함께 나옵니다. | 한도를 올리거나 작업을 더 작게 만드세요 | 작업 자체의 `budget`일 때만 예. `runner.toml`의 한도이면 아니요 |
| `no price for the model` | 비용 한도는 있는데 Claude Code가 쓴 모델의 가격이 없습니다 | 메모에 나온 `[prices."…"]` 항목을 추가하세요 | 아니요 |
| `product usage limit reached` | Claude 요금제의 한도입니다 | 기다리세요. 러너가 알아서 계속합니다. | 아니요 |
| `runner stopping`, `runner restarted` | 러너를 멈추거나 다시 시작했거나, 컴퓨터가 다시 시작되었습니다 | 할 일이 없습니다. 작업을 다시 가져갈 수 있습니다. | 아니요 |
| `lease could not be renewed` | 컴퓨터가 한동안 서버에 연결하지 못했습니다. 예를 들어 잠자기 상태였을 수 있습니다 | 네트워크를 확인하고, 컴퓨터가 잠들지 않게 하세요 | 아니요 |

### 작업을 끝낼 때

| 메모의 이유 | 흔한 원인 | 해야 할 일 | 실패로 셈 |
|---|---|---|---|
| `work could not be pushed` | push 권한이 없거나, `push_url`이 잘못되었거나, 연결이 안 됩니다 | 브랜치는 컴퓨터에 남아 있습니다. 접근 권한을 고치세요. [작업물이 아직 컴퓨터에 있을 때](#작업물이-아직-컴퓨터에-있을-때)를 보세요. | 아니요 |
| `push withheld: possible secret in the work` | 검사에서 비밀처럼 보이는 것이 나왔거나, 변경이 너무 커서 검사할 수 없었습니다 | 로그에 파일과 비밀의 종류가 나옵니다. 브랜치는 컴퓨터에 남아 있습니다. 직접 살펴보세요. | 아니요 |
| `work could not be committed`, `commit timed out` | git이 커밋을 만들지 못했습니다 | 로그를 읽으세요 | 예 |
| `work too large to commit` | 변경된 파일이 `commit_max_mb`(2048 MiB)를 넘습니다 | 작업물이 왜 이렇게 큰지 알아보세요. 예를 들어 git이 무시하지 않는 빌드 산출물일 수 있습니다 | 예 |
| `workspace was tampered with` | 작업 중에 무언가가 git 설정을 바꿨습니다. 본인이 한 일일 수도 있습니다. git 설정이 포함하는 파일을 편집했거나, 그런 파일이 있는 체크아웃의 브랜치를 바꾼 경우입니다. | 그 폴더를 git으로 열지 마세요. 로그를 읽으세요. | 예 |
| `submit was refused` | 서버가 결과를 받아들이지 않았습니다 | 로그를 읽으세요 | 아니요 |

### 서버가 정하는 종료

서버는 러너의 메모 없이 시도를 끝낼 수 있습니다.

| 이유 | 뜻 | 실패로 셈 |
|---|---|---|
| `runner_gone`, `lease_ran_out` | 컴퓨터가 사라졌습니다. 꺼져 있었거나, 잠자기 상태였거나, 네트워크가 없었습니다 | 예 |
| `question_timed_out` | 워커의 질문에 제때 아무도 답하지 않았습니다. [워커의 질문에 답하기](reviewing.ko.md#워커의-질문에-답하기)를 보세요. | 아니요 |
| `force_released` | 리드가 작업을 회수했습니다 | 아니요 |
| `hold_limit` | 다른 계정의 컴퓨터가 작업을 너무 오래(2시간) 맡고 있었습니다 | 아니요 |

## 작업물이 아직 컴퓨터에 있을 때

`cosmea status`에 다음 줄이 나올 수 있습니다:

    kept:       branch agent/example-team-12-1a2b3c4d of example-team#12 (26 h since its task ended; the only copy of its work: delete it with git when no longer wanted)

러너는 작업물이 다른 곳에도 있을 때만 끝난 작업의 브랜치를 삭제합니다. 이 경우에는 다른 곳에 없습니다.
다음 중 하나를 하세요:

- 작업물을 간직하려면 브랜치를 머지하거나 직접 push하세요. 러너가 나중에 시작할 때 브랜치를
  제거합니다.
- 작업물을 버리려면 저장소에서 브랜치를 삭제하세요:
  `git branch -D agent/example-team-12-1a2b3c4d`

`local` 작업이면 브랜치는 내 체크아웃에 있습니다. `git`과 `fork` 작업이면 러너의 사본에 있습니다. 그
위치는 [작업물을 내 컴퓨터로 가져오기](reviewing.ko.md#작업물을-내-컴퓨터로-가져오기)에 나옵니다. 비밀일
수 있는 내용 때문에 push가 보류되었다면, push하기 전에 변경을 읽으세요.

## 에이전트가 보드를 쓸 수 없을 때

| 에이전트의 보고 | 해야 할 일 |
|---|---|
| `This computer is not signed in to the board server. …` | 터미널에서 `cosmea login --server <address>`를 실행한 뒤 다시 시도하세요 |
| `the board server no longer accepts this computer's sign-in: …` | 누군가 이 컴퓨터를 제거했거나 토큰을 교체했습니다. `cosmea login`을 다시 실행하세요. |
| `This computer's sign-in is in the system's secure store, which cannot be read now. …` | 키체인의 잠금을 풀거나 `cosmea login`을 다시 실행하세요. `cosmea whoami`가 무엇이 잘못되었는지 알려 줍니다. |
| `This plugin is for cosmea X, but the installed cosmea program is version Y. …` | 더 오래된 쪽을 업데이트하세요. [새 버전으로 업데이트하기](computers.ko.md#새-버전으로-업데이트하기)를 보세요. 그다음 Claude Code를 다시 시작하세요. |
| Cosmea 도구가 하나도 없음 | Claude Code를 다시 시작하세요. 그래도 안 되면 터미널에서 `cosmea whoami`를 실행하세요. 로그인되어 있지 않으면 도구 목록이 비어 있습니다. 그다음 [Claude Code를 다시 연결](computers.ko.md#claude-code-연결하기)하세요. |
| 워커의 질문이 보이지 않음 | 워커가 에이전트와 같은 컴퓨터에 있을 가능성이 큽니다. [워커의 질문에 답하기](reviewing.ko.md#워커의-질문에-답하기)를 보세요. |

여러 서버에 로그인되어 있으면 플러그인이 어느 서버를 쓸지 알아야 합니다. 플러그인의 `board_address`
옵션을 지정하세요.

## 프로그램의 폴더가 거부될 때

`cosmea runner service install`이 다음과 같은 메시지를 내고 멈춥니다:

    the folder of git /opt/homebrew/bin: /opt/homebrew/bin can be written by other users (mode 775); run `chmod go-w` on it and try again

또는 `cosmea init`이 `… was not started: the group of … can change it`라며 Claude Code를 건너뜁니다.

컴퓨터의 다른 사용자가 그 폴더를 바꿀 수 있다는 뜻입니다. Apple silicon의 Homebrew는
`/opt/homebrew/bin`을 이렇게 설정합니다. `chmod go-w /opt/homebrew/bin`을 실행하거나, 메시지에 나온
폴더로 같은 명령을 실행하세요. 그다음 처음 명령을 다시 실행하세요.
[프로그램의 폴더가 거부될 때](computers.ko.md#프로그램의-폴더가-거부될-때-homebrew)를 보세요.

## 서버가 더 새로운 cosmea를 요구할 때

명령이 다음을 출력하고 멈춥니다:

    this server needs cosmea 0.5.0 or newer (this is cosmea 0.4.9): update cosmea, then run the command again

여기 나온 버전은 예시입니다. [cosmea를 업데이트](computers.ko.md#새-버전으로-업데이트하기)하고 러너를 다시
시작하세요. 그때까지 러너는 작업을 가져가지 않으며, 하고 있던 작업은 보드로 돌아갑니다.
`cosmea status`에는 `refused:` 줄이 나옵니다.

## 로그인할 수 없을 때

| 브라우저의 메시지 | 뜻 |
|---|---|
| `Your email address is not admitted on this server. …` | 운영자가 나를 초대하거나 내 이메일 도메인을 허용해야 합니다. |
| `Your email address is not verified at the sign-in provider. …` | GitHub 같은 로그인 제공자에서 이메일 주소를 확인하세요. 그다음 다시 로그인하세요. |
| `This account is suspended.` | [계정이 정지되었을 때](with-others.ko.md#계정이-정지되었을-때)를 보세요. |

## 로그가 있는 곳

- **서비스로 실행하는 러너:** `cosmea runner service status`가 `log:` 줄에 경로를 출력합니다. 기본
  폴더는 `~/.local/state/cosmea/log/`입니다.
- **터미널에서 실행하는 러너:** 터미널에 로그를 출력합니다. `cosmea runner run --log-file <file>`은
  로그를 파일에 씁니다.

로그에는 git의 오류 텍스트처럼 보드가 받지 않는 자세한 내용이 있습니다. 작업의 텍스트는 없습니다.
컴퓨터의 파일과 폴더 이름이 나오므로, 다른 사람에게 보내기 전에 읽어 보세요.

## 그래도 해결되지 않을 때

[이슈를 여세요](https://github.com/bluelang1/cosmea/issues). 버전(`cosmea --version`), `cosmea doctor`의
관련 줄, 무엇을 했는지 적으세요. 비공개 이름, 주소, 경로는 먼저 지우세요. 보안 문제라면 이슈 대신
[SECURITY.md](../SECURITY.md)(영어)를 따르세요.

## 다음

- [내 컴퓨터](computers.ko.md)
- [결과 리뷰하기](reviewing.ko.md)
- [안내서 첫 페이지](README.ko.md)
