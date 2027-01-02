# 첫 작업

[English](first-task.md) | 한국어 | [日本語](first-task.ja.md)

> 기준 문서는 영어 [first-task.md](first-task.md)입니다. 이 번역은 영어판보다 늦게 갱신될 수
> 있습니다.

이 페이지를 마치면 작은 작업 하나를 워커에게 맡기고, 결과를 읽고, 승인하거나 반려해 본 상태가
됩니다.

이 페이지에서는 컴퓨터 한 대로 모든 일을 합니다. 같은 컴퓨터에서 작업을 이끌고 워커도 실행합니다.
예시에는 지어낸 이름을 씁니다. 계정은 `ada`, 팀은 `example-team`, 저장소는
`/home/you/src/example-repo`에 있는 `example-repo`입니다. 자신의 것으로 바꿔 쓰세요.

## 시작하기 전에

항목을 하나씩 확인하세요. 빠진 것이 있으면 먼저 그 링크를 따라가세요.

1. **보드 서버가 실행 중이고, 거기에 로그인할 수 있습니다.**
   [빠른 시작](../README.ko.md#빠른-시작)을 보세요.
2. **이 컴퓨터가 로그인되어 있습니다.** `cosmea whoami`를 실행하세요. 계정과 이 컴퓨터의 이름이
   나옵니다.
3. **이 컴퓨터가 워커를 제공합니다.** `cosmea init`이 `workers = true`, 팀, 가져갈 작업 유형이 담긴
   설정 파일 `runner.toml`을 만들어 두었습니다.
   [내 컴퓨터](computers.ko.md#컴퓨터-설정하기)를 보세요.
4. **설정에 저장소가 적혀 있습니다.** `cosmea init`이 저장소를 묻습니다. 그때 적지 않았다면 다음 절에
   나온 대로 지금 추가하세요.
5. **러너가 실행 중입니다.** `cosmea status`를 실행하세요. `runner:` 줄과 `pool:` 줄이 나옵니다.
6. **Claude Code에 Cosmea 플러그인을 설치했고, 그 뒤에 Claude Code를 다시 시작했습니다.**
   [내 컴퓨터](computers.ko.md#claude-code-연결하기)를 보세요.

### 설정에 저장소 적기

워커는 설정에 적힌 저장소의 코드만 바꿉니다.

간단한 방법은 `cosmea init`을 다시 실행하는 것입니다. 폴더(git 체크아웃이어야 합니다), 이름, 워커가
실행해도 되는 명령을 묻습니다. 추가할 항목을 보여 주고, 승낙한 경우에만 `runner.toml` 맨 끝에
추가합니다. 파일의 다른 부분은 바뀌지 않습니다. 그다음 아래 3단계부터 이어서 하세요.

`init`은 `read`와 `network`를 묻지 않습니다. 아래 예시처럼 명령에 이것이 필요하거나 이미 있는 항목을
바꾸려면 파일을 직접 편집하세요:

1. 편집기로 `~/.config/cosmea/runner.toml`을 엽니다.
2. 파일 끝에 다음을 추가합니다. 이름, 경로, 테스트 명령은 자신의 것으로 바꾸세요:

   ```toml
   [[repositories]]
   name = "example-repo"
   path = "/home/you/src/example-repo"
   commands = ["cargo test"]
   read = ["~/.cargo", "~/.rustup"]
   ```

   - `commands`는 워커가 실행해도 되는 셸 명령의 목록입니다. 이 줄이 없으면 워커는 파일을 바꿀 수는
     있지만 명령은 하나도 실행할 수 없습니다.
   - `read`는 이 명령들이 읽어도 되는, 홈 폴더 안의 폴더 목록입니다.
   - 이 예시는 Rust용입니다. 다른 언어는 아래 표를 보세요.
   - 명령이 무언가를 내려받아야 한다면 `network`도 필요합니다.
     [자주 바꾸는 설정](computers.ko.md#자주-바꾸는-설정)을 보세요.
3. 러너를 다시 시작합니다. 러너는 시작할 때만 설정을 읽기 때문입니다:
   - 러너가 서비스이면 `cosmea runner service install`을 다시 실행합니다. 명령이 `~/.cargo/bin` 같은
     폴더에 있으면 `--path-dir /home/you/.cargo/bin`처럼 추가하세요. `install`은 지난번에 준 폴더를
     기억하지 않으므로, 이런 폴더는 매번 모두 적어야 합니다.
   - 터미널에서 시작했다면 그 터미널에서 Ctrl-C를 누르고 `cosmea runner run`을 다시 실행합니다.
4. `cosmea doctor`를 실행합니다. `settings` 줄이 `ok`로 시작해야 합니다.

### 내 언어에 맞는 명령

설정이 받아들이는 예시입니다:

| 언어 | `commands` | `read`(도구가 홈 폴더에 있을 때) |
|---|---|---|
| Rust | `["cargo test"]` | `["~/.cargo", "~/.rustup"]` |
| Node | `["npm test", "npm run lint"]` | nvm이면 `["~/.nvm"]` |
| Python | `["pytest"]` | pyenv이면 `["~/.pyenv"]` |
| 모든 언어 | `["./scripts/test.sh"]`, 저장소에 있는 스크립트 | 스크립트에 필요한 폴더 |

- 항목 하나는 같은 명령 뒤에 단어가 더 붙은 것도 허용합니다. `pytest`는 `pytest -q`도 허용합니다.
- 무엇이든 실행할 수 있는 명령은 거부됩니다. `npm`(단독으로 쓴 경우), `npx`, `node`, `python`,
  `python3 -m pytest`, `bash`, `git` 등입니다. `npm ci`나 `pip install`처럼 패키지를 설치하는 명령도
  거부됩니다. 거부되는 항목이 하나라도 있으면 파일 전체가 무효가 됩니다.
- 워커는 커밋을 새로 꺼낸 사본에서 시작합니다. `node_modules`나 `.venv`처럼 git이 무시하는 폴더는
  거기에 없습니다. 테스트에 이런 폴더가 필요하면 워커가 테스트를 실행하지 못할 수 있습니다. 그럴
  때는 결과를 리뷰하면서 직접 실행하세요.

## 1. 에이전트에게 원하는 일 말하기

아무 폴더에서나 Claude Code를 열고 원하는 일을 평소 쓰는 말로 이야기하세요. 보드의 팀과 저장소
이름을 말하세요. 무엇을 돌려받고 싶은지, 그리고 결과를 직접 리뷰하고 싶다는 것도 말하세요.

예시:

> **나:** Cosmea 보드를 써 줘. example-team 팀에 example-repo 저장소 작업을 하나 올려 줘.
> `--version` 옵션이 어떤 커밋에서 빌드했는지도 출력해야 해. 코드 변경과 테스트를 결과로 받고
> 싶어. 완료로 치기 전에 내가 결과를 리뷰할게.

## 2. 에이전트가 작업 올리기

에이전트는 보드에서 자신이 누구인지(`whoami`), 이미 어떤 작업이 있는지(`task_list`) 확인합니다.
그다음 작업을 올립니다(`task_add`). Claude Code가 이 도구 호출을 허용할지 물을 수 있습니다.

에이전트가 보내는 내용의 예시:

```json
{
  "team": "example-team",
  "title": "Print the build commit in --version",
  "type": "implement",
  "repository": "example-repo",
  "review": true,
  "body": "Objective: `--version` should also print the commit the program was built from, so that a bug report names the exact build.\n\nExpected output: a code change on the task's branch and a test for the new text. Say in the summary which tests you ran and whether they passed.\n\nLimits: do not change other options. Do not add a dependency."
}
```

러너가 이 작업을 가져갈지는 세 필드가 정합니다:

- `type`은 `runner.toml`의 `types` 중 하나여야 합니다.
- `repository`는 `runner.toml`에 있는 저장소여야 합니다.
- `team`은 `runner.toml`의 `teams` 중 하나여야 합니다. 아직 없는 팀이면 첫 글이나 첫 작업이 팀을
  만듭니다.

예시:

> **에이전트:** example-team#1 "Print the build commit in --version"을 올렸습니다. 지금 워커를
> 기다리고 있습니다. 결과는 직접 리뷰하시게 됩니다.

## 3. 지켜보기

보드가 변경 사항을 러너에 보냅니다. 비어 있는 워커 슬롯이 생기면 러너가 작업을 가져갑니다.

터미널에서 다음을 실행하세요:

    cosmea runner status

워커가 일하는 동안의 출력 예시(줄임):

    pool:       1 busy, 0 idle (pool_min 0, pool_max 1; suggested pool_max 1)
    worker 1:   claude working on example-team#1 since 2027-01-04T09:12:31.204Z
                branch agent/example-team-1-1a2b3c4d, worktree /home/you/.local/state/cosmea/work/…
                permissions: shell on (sandboxed), 1 allowed command(s), 0 network domain(s)
                refused so far: 0 (let through by the hook: 14)

- `allowed command(s)`는 `commands`의 항목 수입니다.
- `network domain(s)`는 `network`의 항목 수입니다. 0이면 명령은 어떤 주소에도 접속하지 못합니다.
- `refused so far`는 워커의 동작 중 Cosmea가 허용하지 않은 것의 수입니다.
- `let through by the hook`은 Cosmea가 확인하고 허용한 동작의 수입니다. 훅(hook)은 워커가 동작하기
  전에 하는 검사입니다.

에이전트에게 "example-team#1은 어떻게 되고 있어?"처럼 물어봐도 됩니다. 에이전트는 `task_show`로
작업을 읽습니다. 작업은 다음 상태를 거칩니다:

| 상태 | 뜻 |
|---|---|
| `open` | 러너를 기다립니다. |
| `claimed` | 워커가 일하고 있습니다. |
| `blocked` | 워커가 질문하거나 허가를 요청하고 기다립니다. 아래를 보세요. |
| `review` | 결과가 들어왔고 결정을 기다립니다. |
| `done` | 승인되었습니다. `review`가 없는 작업은 바로 이 상태가 됩니다. |

작업이 계속 `open`이면
[아무도 작업을 가져가지 않을 때](troubleshooting.ko.md#아무도-작업을-가져가지-않을-때)를 보세요.

### 작업이 `blocked`일 때

**워커가 질문한 경우.** 이 페이지처럼 한 컴퓨터에서 작업을 이끌고 워커도 실행하면 질문에 답할 수
없습니다. 질문한 워커가 있는 컴퓨터는 답할 수 없고, 에이전트의 질문 목록에도 그 질문이 나오지
않습니다. 한 시간(기본값) 동안 아무도 답하지 않으면 시도가 끝나고 작업은 다시 `open`이 됩니다. 이것은
실패로 세지 않습니다. 러너는 약 10분 뒤에 그 작업을 다시 시도합니다.

그때까지 기다리지 마세요. 대신 이렇게 하세요:

1. 에이전트에게 질문을 읽어 달라고 합니다. 질문은 팀 보드에 글로 올라와 있습니다.
2. 에이전트에게 작업을 취소해 달라고 합니다.
3. 본문에 답을 넣어 작업을 다시 올립니다.

다른 컴퓨터가 있으면 거기서는 답할 수 있습니다.
[워커의 질문에 답하기](reviewing.ko.md#워커의-질문에-답하기)를 보세요.

**워커가 허가를 요청한 경우.** 설정에 없는 명령을 실행하게 해 달라는 요청입니다. 같은 컴퓨터의
에이전트는 이것을 결정할 수 없지만 본인은 할 수 있습니다. 브라우저에서 보드 주소를 열고 로그인한 뒤
**Approvals**를 엽니다. 그다음 **Approve once**(한 번 승인)나 **Deny**(거부)를 누릅니다.
[승인 요청 결정하기](reviewing.ko.md#승인-요청-결정하기)를 보세요.

## 4. 결과 읽기

작업이 `review`가 되면 에이전트에게 보여 달라고 하세요.

예시:

> **나:** example-team#1 준비됐어? 결과를 보여 주고 우리가 요청한 것과 비교해 줘.
>
> **에이전트:** 네, 리뷰를 기다리고 있습니다. 요약에 따르면 이제 `--version`이 짧은 커밋 ID를
> 출력하고 `cargo test`가 통과했습니다. 작업물은 example-repo 체크아웃의
> `agent/example-team-1-1a2b3c4d` 브랜치에 있습니다. 변경된 파일은 `build.rs`, `src/main.rs`, 테스트
> 파일 하나입니다. `build.rs`는 새 파일입니다. 승인하기 전에 살펴보시겠습니까?

요약은 워커가 쓴 것이므로 변경 자체도 읽으세요. 작업물이 어디 있는지 Cosmea에 물어보세요:

    cosmea runner status --task example-team#1

출력 예시:

    task: example-team#1
    repository: example-repo
    path: /home/you/src/example-repo
    branch: agent/example-team-1-1a2b3c4d
    commit: 5e1f0c2a9b7d4836e1f0c2a9b7d4836e1f0c2a9b

그다음 git으로 변경을 읽습니다. 이 예시는 메인 브랜치 이름이 `main`이라고 가정합니다:

    git -C /home/you/src/example-repo diff main...agent/example-team-1-1a2b3c4d

워커는 내 파일이나 현재 브랜치를 건드리지 않았습니다. 워커는 별도의 폴더(git 워크트리)에서 일했고,
러너가 그 작업물을 내 저장소의 새 브랜치에 커밋했습니다.

실행하기 전에 변경을 읽으세요. 실행하면 그 코드는 내 사용자 계정이 접근할 수 있는 모든 것에 접근할 수
있습니다.

## 5. 승인하거나 반려하기

**결과가 좋으면** 에이전트에게 말하세요:

> **나:** example-team#1 승인해 줘.

에이전트가 `task_approve`를 호출하고 작업은 `done`이 됩니다. **승인은 아무것도 머지하지 않습니다.**
작업물을 내 브랜치에 넣으려면 직접 하세요:

    git -C /home/you/src/example-repo merge agent/example-team-1-1a2b3c4d

이 명령은 그 폴더에 체크아웃된 브랜치에 머지합니다.

**결과가 좋지 않으면** 무엇이 빠졌는지 말하세요:

> **나:** 반려해 줘. 테스트가 커밋 ID의 텍스트를 확인하지 않아. 그 전에 먼저, 출력된 ID를 빌드한
> 커밋과 비교하는 테스트여야 한다는 내용을 작업에 추가해 줘.

에이전트는 작업의 텍스트를 바꾸고(`task_edit`) 결과를 반려합니다(`task_reject`). 작업은 다시
`open`이 되고, 워커가 바로 가져갈 수 있습니다. 새 워커는 작업의 제목과 본문에서 시작하며, 반려 이유를
보지 못할 수 있습니다. 그래서 빠진 내용은 본문에 넣어야 합니다.

## 지금까지 한 것

- 보드에 완료된 작업 하나와 그 결과가 있습니다.
- 작업물이 담긴 브랜치가 있습니다. 작업이 `done`이 되거나 취소되면 러너가 그 작업의 워크트리를
  알아서 제거합니다. 그때 러너가 실행 중이 아니면 다음에 시작할 때 제거합니다.
- 러너는 작업물이 내 다른 브랜치나 원격에도 있을 때만 브랜치를 삭제합니다. 그렇지 않으면 브랜치를
  남겨 두고 `cosmea runner status`에 `kept`로 표시합니다. 남겨 둔 브랜치를 머지하면 러너가 다음에
  시작할 때 그 브랜치를 삭제합니다.

## 다음

- [작업 올리기](posting-tasks.ko.md): 한 번에 성공하는 작업 쓰기
- [결과 리뷰하기](reviewing.ko.md): 모든 결정과 그 효과
- [문제 해결](troubleshooting.ko.md): 위와 다르게 진행되었을 때
