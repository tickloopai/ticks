---
name: usage
description: Open the Browser Tick to read and operate web pages in the user's own Chrome, Chromium or Edge through the Tickloop browser extension, with the user's logins — such as a request to check a page, fill in a form or compare items on a site. Load it before opening tick-browser.
---

# Tickloop Browser Tick

`tick-browser` serves the user's browser as a protocol Tick: the tabs in the Agent's own tab group, read and operated through the Tickloop browser extension. The browser can be on this computer or on another one of the user's Tickloop account. Use it when the task needs a page as the user sees it, signed in with the user's accounts, or needs to act on a page. For public pages that only need reading, `WebFetch` is simpler.

## Opening it

Open it through the `tickloop` Skill's flow: `TickManage` with `action: "open"` and `command: ["tick-browser", "browser"]`. It opens as a protocol Tick by itself, so leave out `protocol`. Each session opens its own; several sessions use the browser at once, each in its own tab group, and see only their own tabs.

A browser on this computer needs no login. One on another computer needs Tickloop signed in here with `/login`, and the extension there signed in to the same account. Opening the Tick registers the native messaging host for the browsers the user has, and the Tick connects by itself once one runs with the extension installed, usually within seconds.

Read the state once with `TickRead` and go by its `connection`. The card and `TickRead` show the current tabs even when no update is sent.

## Waiting for an update

Subscribe only when ending a turn to wait for the browser or the user. A connection change, a change to an existing step, a new `last_event` or a change of `different_accounts` or `extension_outdated` can wake you. Opening or navigating a tab, changing the group name or color, and adding a step alone do not.

1. Before working in the browser, cancel your previous wait with `TickManage` (`action: "unsubscribe"`, `subscription` from the earlier answer). An update collected during a turn can predate your last call.
2. After your last call, including `leave_to_user`, start a fresh wait with `TickManage` (`action: "subscribe"`, its `tick_instance_id`, `frequency: "high"`). Keep the returned `subscription`. If already waiting without making calls, keep that subscription. For `ready: false`, check the returned link before relying on updates.
3. Once subscribed, use `TickRead` once to catch anything that happened before the watch started. If still waiting, end the turn. On a `TickUpdate`, check the current state with `TickRead` before acting. An empty `pending` alone does not prove the user finished a step.

A tab the user closed is their decision. When a `TickUpdate` comes because of that, do not open its page again or leave the step again: say in a sentence what was not finished, and end the turn.

## What the state says

| `connection` | What to do |
| --- | --- |
| `connected` | Work: see "Calling the tools" |
| `connecting` | Subscribe as above and wait for the next connection state |
| `waiting` | No browser is connected: see "Waiting for the browser" |
| `choose` | The user must confirm a browser: see "Choosing a browser" |
| `lost` | The browser in use went away: see "When the browser goes away" |
| `refused` | Tell the user the `error`, which says what to do. With a `hint`, the user also has to choose again: see "When the browser goes away" |

Once connected, the state has the `browser` in use, the `tabs` in the Agent's group (`active` marks the one it works in), the steps left to the user (`pending`) and the latest change the extension attributes to the user (`last_event`). Its `label` and `group_color` are how the browser shows this session on its tab group: call it by that `label` when you tell the user about its tabs, so they find it.

`different_accounts` says that the extension and Tickloop are signed in to different accounts. Everything works; tell the user once in this Chat, naming both accounts as it does, and go on.

`extension_outdated` says that the extension is older than this Tick expects. Go on with the task; tell the user, with how to update as it says, when something they need is missing because of it.

## Waiting for the browser

When `connection` is `waiting`, do not stop and hand the task back.

With `just_registered`, there is a browser on another computer, but the extension of one that is open here can take half a minute to connect for the first time. Say in one sentence that you are waiting for the browser, ask nothing, do not offer the install page, and end the turn, subscribed to the Tick. Go by the state of the next `TickUpdate`.

Without it:

1. Tell the user in one sentence that you are waiting for Chrome, Chromium or Edge with the Tickloop extension, and ask whether you should open the extension's install page in case it is not installed yet. Open it only once the user agrees, with `Bash` (`open <url>` on macOS, `xdg-open <url>` on Linux), where `<url>` is the state's `install_url`. Without `install_url` there is no page to open: say how its development build is loaded, as the `hint` says.
2. End the turn, subscribed to the Tick. Do not read the state again and again, and do not ask the user to tell you when it connected.
3. When a `TickUpdate` shows `connected`, carry on with the user's task where it was, without asking again.
4. When it shows `long_wait` (no browser for over a minute), ask the user, with the likely reasons the `hint` gives. If you have not offered the install page yet, offer it now.

`other_computers`, when the state has it, says why no browser on another computer can be used, such as that the user is not signed in to Tickloop here (`/login`). Mention it when the user has no browser on this computer or wants one on another.

## When the browser goes away

When `connection` is `lost`, the browser in use (`browser`) was closed, or the connection to its computer was lost, which is often over in seconds. The Tick goes on by itself only in what is certainly the same browser, connected the same way as before. The `hint` says whether it waits for that or the user has to choose again.

1. Do what needs no browser, or end the turn, subscribed to the Tick. Do not repeat an action, and do not take another browser.
2. When a `TickUpdate` shows `connected`, read the page before you go on: what you did last may or may not have taken effect.
3. When it shows `long_wait`, tell the user which browser is gone, and end the turn.
4. When the `hint` says that the user has to choose again or that the browser is connected another way, tell them that `browser` was lost and which `browsers` are there, and ask. Call `use_browser` only with their answer, also when the label is the same: the tabs and a stop from before do not come along.

## Choosing a browser

The user decides which browser you work in. When it opens, the Tick takes the one they chose last if it is connected, or else the only one on this computer, or else, with none here, the only one on another computer if that computer has a name. In every other case they choose. While the state has `just_registered`, it waits for one on this computer before it takes or offers one on another.

- When `connection` is `choose`, ask the user which of the `browsers` to use, by their `label`, then call `use_browser` with its `id` and `label`, copied as they are: the user may be asked to allow it, and reads the label there. When they cannot tell them apart, `show_browser` has one show its label in its own window. Two can have the same `id` on two computers: give `show_browser` the `label` too then. When `show_browser` fails with `not_shown`, the user sees no name: call `browsers` again. When two also have the same label (`label_ambiguous`), ask the user to give one of them another name in its extension.
- One whose `label` begins with `another computer` is not taken again by itself after it went away: when it is back among the `browsers`, ask the user whether to go on in it.
- When the user wants another browser, or you need to see which there are, `browsers` lists them, those on other computers too (`other_computer`); each `label` begins with the computer's name.
- When the user wants a browser on another computer, call `browsers` with `other_computers: true`. When it is not listed, the answer's `other_computers` says why: tell the user what to do as it says.
- The programs of a browser on another computer, and the files it saves, are on that computer, and so is what the user sees of it: say which computer when you ask the user to do something there.
- With such a browser, `upload_file` takes paths of files on your own computer all the same, and `fetch_download` copies a finished download to `save_to`, a new file on your computer. Fetch only what the task needs. When its outcome is unknown, look whether the file is there before you call again. `too_slow` means the files did not get across in the time of a call, and nothing was done: send fewer or smaller ones, or tell the user.
- Use another browser in place of one that is `lost` only when the user says so, also when it is the only one left. Its tabs and the sites it is signed in to are others.

## Calling the tools

Use `TickDescribe` once after the browser connected, and work from that answer. Its description says how to work in a browser, including what is the user's own to do there: follow it. The tools come from the extension, so describe again only when a call is refused because its revision no longer matches, or after the browser connected anew.

Then use `TickCall`. An action's receipt is its check, and it says what changed: read the page or the state again only when you need something the receipt does not say. Tickloop asks for approval in this Chat. Older extensions may also ask in the browser. For `waiting_for_approval`, tell the user what needs approval and pass along the link in the error if present. Wait for their decision.

A step that is the user's own is marked with the extension's `leave_to_user`. It stays in `pending`, and on the page, until your next call that works in that tab or the tab closes. If you need to wait, subscribe after that call to `leave_to_user` as described above.

When the user stops work (`stopped`), stop and ask how to go on, even with `not_run`. When the error says that Resume is needed, tell the user what it says, and do not try again before they say they pressed it. Otherwise `not_run` means the call did nothing and you may repeat it if still needed. For other errors check the `code`.

- `outcome_unknown` means the call may have taken effect, even without approval. Check the relevant page, `tabs`, `pending` or destination file before deciding what to do.
- After `use_browser` fails, check whether the choice was saved and read the current `connection` and `browser`. The session may still open after a timeout. A disconnection or timeout alone tells you nothing about what changed.

## Giving the user a screenshot

The result of a screenshot names the file Tickloop kept of it ("Image kept to Read back: <path>"). When the user wants the image, copy that file with `Bash` to where they want it, or where they keep such files, and tell them the path. It is the image you saw, with secret fields greyed out. Save none the user did not ask for.

This Skill describes how to open the Tick and use its results, not a second catalog of its tools: `TickDescribe` is the authority.
