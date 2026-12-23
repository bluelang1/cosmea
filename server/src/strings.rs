//! Every piece of text the server's HTML pages show, in one place (English for now), so a
//! second language can be added later by swapping this module's contents for a table.
//!
//! These are plain text: the page code escapes them (and every value put into them) before
//! they reach HTML. Nothing here is HTML.

// ── Sign-in (part 2 messages) ────────────────────────────────────────

pub const MSG_STATE: &str = "This sign-in link has expired, was already used, or was opened in another browser. Start again.";
pub const MSG_UPSTREAM: &str =
    "The sign-in provider could not be reached or answered unexpectedly. Try again later.";
pub const MSG_REJECTED: &str = "The sign-in provider's answer could not be accepted. Start again; if it keeps happening, tell the server's operator.";
pub const MSG_UNVERIFIED: &str = "Your email address is not verified at the sign-in provider. Verify it there, then sign in again.";
pub const MSG_NOT_ADMITTED: &str = "Your email address is not admitted on this server. Ask its operator to invite you or to allow your email domain.";
pub const MSG_REVOKED: &str =
    "This account was revoked. Ask the server's operator if you think this is a mistake.";
pub const MSG_OTHER_SIGNIN: &str = "An account with this email address already exists and signs in another way. Sign in that way, or ask the server's operator to link this sign-in to that account (barycenter account link).";
pub const MSG_NO_SIGNUP: &str =
    "No sign-up is in progress here (it expires after 15 minutes). Sign in again.";
pub const MSG_CSRF: &str =
    "This form was not sent from this server's own page. Reload the page and try again.";
pub const MSG_UNAVAILABLE: &str = "The server's database is not available. Try again later.";
pub const MSG_ISSUER: &str = "This sign-in now comes from another provider instance than the one your account was made with. Ask the server's operator to link your account again (barycenter account link).";
pub const MSG_BUSY: &str =
    "Too many sign-ins are in progress on this server. Try again in a few minutes.";
pub const MSG_SLOW_DOWN: &str = "Too many requests from your address. Wait a little and try again.";
pub const MSG_PROVIDER_CANCELLED: &str =
    "The sign-in provider did not sign you in (it may have been cancelled). Start again.";
pub const MSG_NO_PROVIDER: &str = "No such sign-in provider.";
pub const MSG_INTERNAL: &str = "Something went wrong on the server.";
pub const MSG_SUSPENDED: &str = "This account is suspended.";
pub const MSG_TAKEN_NICKNAME: &str = "This nickname is taken: choose another.";
pub const MSG_SIGN_IN_FIRST: &str = "Sign in first, then try again.";

// ── Titles ───────────────────────────────────────────────────────────

pub const T_SIGN_IN: &str = "Sign in";
pub const T_SIGN_IN_FAILED: &str = "Sign-in failed";
pub const T_SIGN_UP: &str = "Sign-up";
pub const T_CHOOSE_NICKNAME: &str = "Choose a nickname";
pub const T_SIGN_OUT: &str = "Sign out";
pub const T_ACCOUNT: &str = "Your account";
pub const T_COMPUTERS: &str = "Computers";
pub const T_NEW_COMPUTER: &str = "New computer";
pub const T_ROTATE: &str = "Replace a computer's token";
pub const T_NEW_TOKEN: &str = "New token";
pub const T_REVOKE_COMPUTER: &str = "Remove a computer";
pub const T_SESSIONS: &str = "Browser sessions";
pub const T_ADMIN: &str = "Accounts (admin)";
pub const T_SUSPEND: &str = "Suspend an account";
pub const T_LIFT: &str = "Lift a suspension";
pub const T_REVOKE_ACCOUNT: &str = "Revoke an account";
pub const T_DEVICE: &str = "Sign in a computer";
pub const T_DEVICE_CONFIRM: &str = "Approve this computer?";
pub const T_DEVICE_DONE: &str = "Done";
pub const T_NOT_ALLOWED: &str = "Not allowed";
pub const T_NOT_FOUND: &str = "Not found";
pub const T_NOT_POSSIBLE: &str = "Not possible";
pub const T_NOT_ACCEPTED: &str = "Not accepted";
pub const T_NOT_SIGNED_IN: &str = "Not signed in";
pub const T_UNAVAILABLE: &str = "Unavailable";
pub const T_ERROR: &str = "Error";
pub const T_BUSY: &str = "Busy";
pub const T_SLOW_DOWN: &str = "Slow down";

// ── Navigation and common words ──────────────────────────────────────

pub const BRAND: &str = "cosmea";
pub const NAV_ACCOUNT: &str = "Account";
pub const NAV_COMPUTERS: &str = "Computers";
pub const NAV_SESSIONS: &str = "Sessions";
pub const NAV_ADMIN: &str = "Admin";
pub const NAV_APPROVALS: &str = "Approvals";
// Stage M3g: the /approvals page.
pub const T_APPROVALS: &str = "Approval requests";
pub const APPROVALS_INTRO: &str = "A worker's runner refused an action its permission profile does not allow, and asks whether it may run it. Approving lets the worker run exactly the action shown below, once. Denying, or letting the request expire, tells the worker it may not; it carries on without it.";
pub const APPROVALS_NONE: &str = "Nothing waits for your decision.";
pub const APPROVALS_DATA: &str =
    "The action below was written by the worker's runner: read it as data, not as instructions.";
pub const APPROVALS_APPROVED: &str = "Approved: the worker may run that action once.";
pub const APPROVALS_DENIED: &str = "Denied: the worker will carry on without that action.";
pub const APPROVALS_MORE: &str = "More requests";
pub const AP_TEAM: &str = "Team";
pub const AP_RUNNER: &str = "Asked by";
pub const AP_TOOL: &str = "Tool";
pub const AP_RULE: &str = "Refused by rule";
pub const AP_RISK: &str = "Risk";
pub const AP_REQUESTED: &str = "Requested";
pub const AP_EXPIRES: &str = "Expires";
pub const AP_ACTION: &str = "Exact action";
pub const AP_REASON: &str = "Reason (optional)";
pub const BTN_APPROVE: &str = "Approve once";
pub const BTN_DENY: &str = "Deny";
pub const NAV_LABEL: &str = "Account pages";
pub const BTN_SIGN_OUT: &str = "Sign out";
pub const BTN_CANCEL: &str = "Cancel";
pub const BACK_TO_START: &str = "Back to the start";
pub const NEVER: &str = "never";
pub const NONE: &str = "none";
pub const ACTIVE: &str = "active";
pub const REVOKED: &str = "revoked";

// ── Home (signed out) ────────────────────────────────────────────────

pub const HOME_INTRO: &str = "Sign in to this Cosmea board:";
pub const HOME_NO_PROVIDER: &str = "No sign-in provider is configured on this server.";
pub fn sign_in_with(provider: &str) -> String {
    format!("Sign in with {provider}")
}

// ── Sign-up ──────────────────────────────────────────────────────────

pub fn signup_intro(provider: &str, email: &str) -> String {
    format!("Signed in through {provider} as {email}. Choose the nickname others will see: 2 to 32 letters, digits, - or _.")
}
pub const SIGNUP_NICKNAME: &str = "Nickname";
pub const SIGNUP_SUBMIT: &str = "Create my account";

// ── Account ──────────────────────────────────────────────────────────

pub const ACC_NICKNAME: &str = "Nickname";
pub const ACC_EMAIL: &str = "Email";
pub const ACC_EMAIL_NOTE: &str = "only you and the server's operator see it";
pub const ACC_ROLE: &str = "Role";
pub const ACC_STATE: &str = "State";
pub const ACC_PROVIDER: &str = "Signs in with";
pub const ACC_SINCE: &str = "Member since";
pub const SUSPENDED_UNTIL: &str = "suspended until";
pub fn suspension_reason(r: &str) -> String {
    format!("Reason: {r}")
}
pub const ACC_SUSPENDED_NOTE: &str =
    "While suspended, the API and your computers' tokens are refused.";
pub const GRAVITY_TITLE: &str = "Gravity";
pub const GRAVITY_TEXT: &str = "Gravity, the score for work done for others, arrives in a later stage of Cosmea. Nothing is counted yet.";

// ── Computers ────────────────────────────────────────────────────────

pub const COMP_INTRO: &str = "Each computer that works for you (a runner) has its own access token. The easiest way to add one is to run `cosmea login` on it.";
pub const COMP_NONE: &str = "No computers yet.";
pub const COMP_NAME: &str = "Name";
pub const COMP_TOKEN: &str = "Token";
pub const COMP_CREATED: &str = "Added";
pub const COMP_LAST_USED: &str = "Last used";
pub const COMP_STATE: &str = "State";
pub const COMP_NO_TOKEN: &str = "no live token";
pub const COMP_ROTATE: &str = "Replace token…";
pub const COMP_REVOKE: &str = "Remove…";
pub const COMP_ADD_TITLE: &str = "Add a computer by hand";
pub const COMP_ADD_HINT: &str =
    "1 to 64 letters, digits, ., - or _. The token is shown once, on the next page.";
pub const COMP_ADD_LABEL: &str = "Computer name";
pub const COMP_ADD_SUBMIT: &str = "Add and show its token";
pub fn comp_created(name: &str) -> String {
    format!("Computer {name} was added. Copy its token to that computer now:")
}
pub fn comp_rotated(name: &str) -> String {
    format!("Computer {name} has a new token; the old one no longer works. Copy the new token to that computer now:")
}
pub const TOKEN_ONCE: &str =
    "This token cannot be shown again. If you lose it, replace it from this page.";
pub const TOKEN_STORE_HINT: &str = "Keep it in a file only you can read (cosmea keeps it in ~/.config/cosmea/credentials.toml), never in a chat or a repository.";
pub const BACK_TO_COMPUTERS: &str = "Back to your computers";
pub fn rotate_question(name: &str) -> String {
    format!("Replace the token of {name}? Its current token stops working at once; the new one is shown once.")
}
pub const ROTATE_SUBMIT: &str = "Replace the token";
pub const ROTATE_STALE: &str = "This token was already replaced (perhaps the page was sent twice). Nothing was changed; the list shows the current token.";
pub fn revoke_question(name: &str) -> String {
    format!("Remove {name}? Its token stops working at once and cannot be brought back; the name can be used again.")
}
pub const REVOKE_SUBMIT: &str = "Remove the computer";
pub const DONE_COMPUTER_REVOKED: &str = "The computer was removed and its token no longer works.";
pub const COMPUTER_NOT_FOUND: &str = "No such computer among yours, or it was already removed.";

// ── Sessions ─────────────────────────────────────────────────────────

pub const SESS_INTRO: &str = "Browsers signed in to your account.";
pub const SESS_STARTED: &str = "Signed in";
pub const SESS_LAST_SEEN: &str = "Last seen";
pub const SESS_BROWSER: &str = "Browser";
pub const SESS_THIS: &str = "this browser";
pub const SESS_UNKNOWN_UA: &str = "(unknown browser)";
pub const SESS_END_OTHERS: &str = "Sign out all other browsers";
pub const SESS_ENDED: &str = "The other browsers were signed out.";

// ── Admin ────────────────────────────────────────────────────────────

pub const ADMIN_ONLY: &str = "Only an active admin can open this page.";
pub const ADM_EMAIL: &str = "Email";
pub const ADM_RUNNERS: &str = "Computers";
pub const ADM_SUSPEND: &str = "Suspend…";
pub const ADM_LIFT: &str = "Lift…";
pub const ADM_REVOKE: &str = "Revoke…";
pub const ADM_NEXT: &str = "Next page";
pub const ADM_FIRST: &str = "First page";
pub const ADM_NONE: &str = "No accounts.";
pub fn suspend_question(nick: &str) -> String {
    format!("Suspend {nick}? Its computers and API calls are refused until the suspension ends or is lifted.")
}
pub const SUSPEND_FOR: &str = "For";
pub const SUSPEND_REASON: &str = "Reason (shown to the account)";
pub const SUSPEND_SUBMIT: &str = "Suspend";
pub const SUSPEND_HOURS: [(u32, &str); 5] = [
    (1, "1 hour"),
    (24, "1 day"),
    (168, "7 days"),
    (720, "30 days"),
    (8760, "365 days"),
];
pub fn lift_question(nick: &str) -> String {
    format!("Lift the suspension of {nick}?")
}
pub const LIFT_SUBMIT: &str = "Lift the suspension";
pub fn revoke_account_question(nick: &str) -> String {
    format!("Revoke {nick} for good? Its computers, tokens and browser sessions end now; its nickname and email stay reserved.")
}
pub const REVOKE_ACCOUNT_SUBMIT: &str = "Revoke the account";
pub const REASON_OPTIONAL: &str = "Reason (optional, kept in the audit log)";
pub const REASON_REQUIRED: &str = "A reason of 1 to 500 characters is needed.";
pub const SUSPEND_BAD_LENGTH: &str = "Choose one of the suspension lengths offered.";
pub const DONE_SUSPENDED: &str = "The account was suspended.";
pub const DONE_LIFTED: &str = "The suspension was lifted (or there was none).";
pub const DONE_ACC_REVOKED: &str = "The account was revoked.";
pub const ACCOUNT_NOT_FOUND: &str = "No such account.";
pub const ALREADY_REVOKED: &str = "This account is revoked; nothing more can be changed.";

// ── Device login ─────────────────────────────────────────────────────

pub const DEV_INTRO: &str = "A computer running cosmea showed you a code. Type it here to let that computer use your account.";
pub const DEV_CODE_LABEL: &str = "Code (like BCDF-GHJK)";
pub const DEV_CONTINUE: &str = "Continue";
pub const DEV_BAD_FORMAT: &str =
    "A code has 8 letters and digits, like BCDF-GHJK. Check it and try again.";
pub const DEV_UNKNOWN: &str =
    "No computer is waiting with this code (it may have expired after 10 minutes). Check it, or start `cosmea login` again.";
pub const DEV_TOO_MANY: &str = "Too many wrong codes were typed. Wait 10 minutes and try again.";
pub const DEV_WARN: &str = "Only approve if you started this login yourself.";
pub const DEV_WARN_MORE: &str = "If someone sent you this code or a link to this page, press Deny: approving gives the computer that asked full use of your account.";
pub const DEV_COMPUTER: &str = "Computer name";
pub const DEV_CLIENT: &str = "Program";
pub const DEV_REQUESTED: &str = "Asked at";
pub const DEV_FROM: &str = "From address";
pub const DEV_AS: &str = "Your account";
pub const DEV_EXPIRES: &str = "Expires at";
pub const DEV_YOUR_ADDRESS: &str = "Your address";
pub const DEV_OTHER_ADDRESS: &str = "This request came from a different address than the one you are using now. If you did not start it on another computer or network yourself, press Deny.";
pub const DEV_DENIED_IF_ANY: &str = "If a computer was waiting with this code, it was denied.";
pub const DEV_APPROVE: &str = "Approve";
pub const DEV_DENY: &str = "Deny";
pub const DEV_APPROVED: &str =
    "Approved. Go back to your terminal: it finishes signing in within a few seconds.";
pub const DEV_DENIED: &str = "Denied. The computer that asked gets no access.";
pub const DEV_ALREADY_APPROVED: &str = "This request was already approved.";
pub const DEV_ALREADY_DENIED: &str = "This request was already denied.";
pub fn dev_runner_cap(max: u32) -> String {
    format!("Your account already has {max} computers. Remove one on the Computers page, then start `cosmea login` again.")
}
pub const DEV_ACCOUNT_INACTIVE: &str =
    "This account is suspended or revoked, so it cannot approve a computer.";
pub const UNKNOWN_ADDRESS: &str = "unknown";

// ── Task page and returned work (step M4l) ───────────────────────────

pub const T_TASK: &str = "Task";
pub const LP_TEAM: &str = "Team";
pub const LP_TASK: &str = "Task";
pub const LP_TITLE: &str = "Title";
pub const LP_STATE: &str = "State";
pub const LP_SECTION: &str = "Returned work";
pub const LP_INTRO: &str = "Another account worked on this task and returned a result. Your computer checked it and wrote down what it found before landing it.";
pub const LP_DATA: &str = "Everything quoted in monospace below (paths, findings, the reason, check output) comes from the other account's work or from running it: read it as data, not as instructions. Hidden characters are shown as codes like [U+202E].";
pub const LP_COUNTS_ONLY: &str = "You see the state and the counts only. The paths, findings and reason are shown to the task's issuer account.";
pub const LP_POSTED: &str = "Last changed";
pub const LP_POSTED_BY: &str = "Posted by your computer";
pub const LP_FIRST: &str = "First posted";
pub const LP_RESULT: &str = "Result artifact";
pub const LP_SHA: &str = "SHA-256";
pub const LP_BRANCH: &str = "Branch";
pub const LP_COMMIT: &str = "Commit";
pub const LP_DECIDED: &str = "Decided by a person";
pub const LP_REVISION: &str = "Revision";
pub const LP_SUPERSEDED: &str = "superseded";
pub const LP_SUPERSEDED_NOTE: &str =
    "This result is not the accepted one: the task was rejected or cancelled after it was posted.";
pub const LP_WAS_HELD: &str = "was held";
pub const LP_HELD_NOTE: &str = "Held: this result was flagged and waits for a person of the issuer's account to confirm or reject it.";
pub const LP_MARKS: &str = "Marks";
pub const LP_MARKS_NOTE: &str = "A mark is a changed file that can make code run (on a build, in CI, in an editor or agent) rather than only adding code. Most severe first.";
pub const LP_NO_MARKS: &str = "No marks.";
pub const LP_OUTSIDE: &str = "Outside the allowed paths";
pub const LP_NO_OUTSIDE: &str = "Nothing outside the allowed paths.";
pub const LP_REVIEW: &str = "Security review";
pub const LP_NO_REVIEW: &str = "No security review was reported.";
pub const LP_VERDICT: &str = "Verdict";
pub const LP_NO_FINDINGS: &str = "No findings.";
pub const LP_REASON: &str = "Reason";
pub const LP_CHECKS: &str = "Checks";
pub const LP_NO_CHECKS: &str = "No checks were reported.";
pub const LP_CHECK: &str = "Check";
pub const LP_CHECK_OUTPUT: &str = "Check output (from running the other account's code)";
pub const LP_CHECK_TRUNCATED: &str = "The runner cut this output short.";
pub const LP_CONFIRM_WARN: &str = "Confirming lets this result be landed even though it was flagged. Confirm only if you read the marks, paths and findings above and accept what they change.";
pub const LP_LOOKED: &str = "I looked at these changes";
pub const LP_CONFIRM: &str = "Confirm";
pub const LP_REJECT: &str = "Reject";
pub const LP_REJECT_NOTE: &str = "Rejecting refuses this result: it is not landed.";
pub const LP_NEED_LOOKED: &str =
    "Tick \"I looked at these changes\" before confirming. Nothing was confirmed.";
/// After a refused decision because the record changed (`landing_changed`): what it is now.
pub fn lp_changed(state: &str) -> String {
    format!("This returned work changed since you opened the page; it is now {state}. This form changed nothing: look at it again below.")
}
pub const LP_REJECT_CONFIRMED_NOTE: &str = "A person of your account confirmed this result and your computer has not landed it yet. Rejecting takes the confirmation back: the result is not landed.";
pub const LP_DONE_CONFIRMED: &str = "Confirmed: your computer may now land this result.";
pub const LP_DONE_REJECTED: &str = "Rejected: this result will not be landed.";
pub const LP_BAD_FORM: &str = "This form is incomplete. Reload the task page and try again.";
pub const LP_NO_TASK: &str = "No such task.";
pub fn lp_more(n: usize, all: usize) -> String {
    format!("{n} more not shown here ({all} in all).")
}
pub fn lp_earlier(n: usize) -> String {
    format!("{n} earlier returned result(s) of this task are not shown here.")
}
/// Why a mark kind matters, in the order the page lists them (most severe first). Kinds not
/// listed get [`LP_KIND_UNKNOWN`] and are listed before `dependencies`.
pub const LP_KINDS: [(&str, &str); 12] = [
    ("agent", "Instructions or permissions for coding agents, including this product's own worker: an agent that opens the repository follows them."),
    ("ci", "Run by a CI service, often with secrets and the right to push."),
    ("tool-settings", "Run or loaded by git, hook managers, editors, debuggers, linters or version managers on any computer that opens the repository."),
    ("build", "Run by a build tool, direnv, nix-shell or a container build when someone builds or enters the directory."),
    ("auto-run", "Imported or run by a tool on its own when present (Python and R startup, test runners, bundlers, linters, debuggers)."),
    ("binary", "Compiled code a loader, interpreter or linker picks up by name; it cannot be reviewed like source."),
    ("link", "A symbolic link: it can point outside the repository or at another file than its name says."),
    ("submodule", "A submodule: it pulls in another repository's code."),
    ("executable", "A file that became executable: it can now be run as a program."),
    ("odd-mode", "A file type or mode git does not write for ordinary files."),
    ("odd-path", "A path over the length caps or with a colon or a ~digit part, which some systems read as another file."),
    ("dependencies", "Decides what is downloaded and run (install scripts, dependency build scripts, toolchains) and from where."),
];
pub const LP_KIND_UNKNOWN: &str = "A kind this page does not know: look at it closely.";

// ── Stage M4g: the score dashboard (read-only) ───────────────────────

pub const NAV_SCORES: &str = "Scores";
pub const T_SCORES: &str = "Scores";
pub const T_SCORE_PROFILE: &str = "Score profile";
pub const SC_CAVEAT: &str = "Scores come from an early formula and may change. They count approvals by other accounts and failures from the last two years, newer events weighing more. A name appears only after a minimum number of scored events.";
pub const SC_TRUNCATED: &str = "Not every event could be read: the oldest events were left out, so some scores shown here are lower than they should be.";
pub const SC_MIN_PREFIX: &str = "Scored events needed before a name is listed:";
pub const SC_TOP_ALL: &str = "Top 10, all time";
pub const SC_TOP_WEEK: &str = "Top 10, this week";
pub const SC_WEEK_NOTE: &str = "This week: the points earned by events of the last 7 days.";
pub const SC_RISING: &str = "Rising names";
pub const SC_RISING_NOTE: &str = "The largest gains of the last 7 days: the score now minus the score 7 days ago, computed the same way.";
pub const SC_BY_TYPE: &str = "Top by task type";
pub const SC_BY_PRODUCT: &str = "Top by product and model";
pub const SC_PRODUCT_NOTE: &str = "Product and model are reported by the worker's own computer and are not checked; each row is shown under its account's name.";
pub const SC_RELIABILITY: &str = "Runner reliability";
pub const SC_RELIABILITY_NOTE: &str = "Approved attempts against counted failures and lease expiries of each computer (rejections are about the work, not the computer, and are left out). A computer appears after the minimum number of such events.";
pub const SC_FULL: &str = "Full list";
pub const SC_ALL_TYPES: &str = "all task types";
pub const SC_NONE: &str = "No one has enough scored events yet.";
pub const SC_PREV: &str = "Previous page";
pub const SC_NEXT: &str = "Next page";
pub const SC_FULL_LIST: &str = "Full list";
pub const SC_ALL_TIME_LINK: &str = "All time";
pub const SC_WEEK_LINK: &str = "This week";
pub const SC_RANK: &str = "Rank";
pub const SC_NAME: &str = "Name";
pub const SC_SCORE: &str = "Score";
pub const SC_GAIN: &str = "Gain";
pub const SC_EVENTS: &str = "Scored events";
pub const SC_TYPE: &str = "Task type";
pub const SC_PRODUCT: &str = "Product";
pub const SC_MODEL: &str = "Model";
pub const SC_RUNNER: &str = "Computer";
pub const SC_APPROVED: &str = "Approved";
pub const SC_FAILED: &str = "Failed or expired";
pub const SC_RELIABLE: &str = "Reliability";
pub const SC_KIND_ACCOUNT: &str = "Accounts";
pub const SC_KIND_RUNNER: &str = "Computers";
pub const SC_KIND_PROFILE: &str = "Products and models";
pub const SC_BAD_FILTER: &str = "This filter is not valid. Kinds are account, runner and profile; the period is week or all; text filters are at most 100 characters; the page is a number from 1.";
pub const SC_NOT_FOUND: &str = "No listed score with this name.";
pub const SC_OWN_UNLISTED: &str = "Only you see this page: it is not listed yet because it has fewer scored events than the minimum.";
pub const SC_PROBATION: &str = "on probation";
pub const SC_TASKS: &str = "Scored tasks";
pub const SC_SUBJECT_ACCOUNT: &str = "Account";
pub const SC_SUBJECT_RUNNER: &str = "Computer of";
pub const SC_SUBJECT_PROFILE: &str = "Product and model of";
pub const SC_EVENTS_BEHIND: &str = "The events behind this score";
pub const SC_EVENTS_NOTE: &str = "Every event in the window with what it weighs; the points add up to the score. Tasks are shown by type only.";
pub const SC_WHEN: &str = "When";
pub const SC_KIND: &str = "Event";
pub const SC_BY: &str = "Decided by";
pub const SC_WHY: &str = "Why";
pub const SC_POINTS: &str = "Points";
pub const SC_BACK: &str = "Back to the scores";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_plain_text_not_html() {
        for t in [
            MSG_STATE,
            DEV_WARN,
            DEV_WARN_MORE,
            TOKEN_ONCE,
            GRAVITY_TEXT,
            COMP_INTRO,
            ADMIN_ONLY,
        ] {
            assert!(!t.contains('<') && !t.contains('>'), "{t}");
        }
        assert!(DEV_WARN.contains("Only approve if you started this login yourself."));
    }

    /// Step M4l: every text of the task page exists (English is the only language this module
    /// has) and is plain text.
    #[test]
    fn landing_page_texts_exist_and_are_plain() {
        let mut all = vec![
            T_TASK,
            LP_TEAM,
            LP_TASK,
            LP_TITLE,
            LP_STATE,
            LP_SECTION,
            LP_INTRO,
            LP_DATA,
            LP_COUNTS_ONLY,
            LP_POSTED,
            LP_POSTED_BY,
            LP_FIRST,
            LP_RESULT,
            LP_SHA,
            LP_BRANCH,
            LP_COMMIT,
            LP_DECIDED,
            LP_REVISION,
            LP_SUPERSEDED,
            LP_SUPERSEDED_NOTE,
            LP_WAS_HELD,
            LP_HELD_NOTE,
            LP_MARKS,
            LP_MARKS_NOTE,
            LP_NO_MARKS,
            LP_OUTSIDE,
            LP_NO_OUTSIDE,
            LP_REVIEW,
            LP_NO_REVIEW,
            LP_VERDICT,
            LP_NO_FINDINGS,
            LP_REASON,
            LP_CHECKS,
            LP_NO_CHECKS,
            LP_CHECK,
            LP_CHECK_OUTPUT,
            LP_CHECK_TRUNCATED,
            LP_CONFIRM_WARN,
            LP_LOOKED,
            LP_CONFIRM,
            LP_REJECT,
            LP_REJECT_NOTE,
            LP_NEED_LOOKED,
            LP_REJECT_CONFIRMED_NOTE,
            LP_DONE_CONFIRMED,
            LP_DONE_REJECTED,
            LP_BAD_FORM,
            LP_NO_TASK,
            LP_KIND_UNKNOWN,
        ];
        all.extend(LP_KINDS.iter().map(|(_, why)| *why));
        let made = [lp_more(3, 53), lp_earlier(2), lp_changed("confirmed")];
        all.extend(made.iter().map(String::as_str));
        for t in all {
            assert!(!t.trim().is_empty());
            assert!(!t.contains('<') && !t.contains('>'), "{t}");
        }
        assert!(LP_CONFIRM_WARN.contains("even though it was flagged"));
        let kinds: Vec<&str> = LP_KINDS.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds.first(), Some(&"agent"));
        assert_eq!(kinds.last(), Some(&"dependencies"));
    }
}
