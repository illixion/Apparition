# Apparition as a developer tool: the redesign

Status: agreed direction, 2026-12-27. Work is on branch `desktop-revamp`. "Done" below means merged there
with its tests passing; everything else is a plan.

## What Apparition is for

1. **Do what Apple doesn't:** build, install, run, debug and update your own apps on your own devices
   without Xcode's window, from any computer, by hand or through an agent.
2. **Keep apps running past seven days**, including when you and the device are away from the Mac.

Installing other people's apps uses the same machinery and stays, but it no longer shapes the app. The
desktop's Install/Develop switch goes away.

## What was wrong

Measured on the maintainer's Mac on 2026-12-27, over 30 days of kept builds:

- **Agents' builds were thrown away.** 165 of 211 kept builds were made from uncommitted code. A kept build
  was matched on Git state, paths and the builder's own hash, so committing that code, building in another
  checkout or updating Apparition made it a miss. Only one of the 211 repeated an earlier fingerprint.
- **Agents couldn't see app management.** The `apps` MCP server has six tools, all for apps that are already
  running. Building, installing and updating exist only as command-line flags that an agent has to remember.
  Agents also still start DebugTrace's Python copy of that server, not `apparition mcp`.
- **The Store lives and dies with the window.** On 2026-12-26 a WebKit deadlock froze the app, and with it
  the Store, the companion relay and the Mac's shutdown.
- **Three web engines.** WebKit, WebView2 and WebKitGTK each bring their own bugs. Longwave ships Electron.

## The pieces

```
 agent ── apparition mcp ─┐
 terminal ── apparition ──┤              ┌─ builds (apparition build), kept builds
 desktop app (GPUI) ──────┼─► the Store ─┼─ devices, installs, updates, expiry
 browser (web pages) ─────┤   (process)  ├─ approvals
 Apparition on devices ───┘              └─ traces, crash reports, debug servers
```

**The Store is its own process, and everything else is a client of it.** Anything one client can do, the
others can, because it's an operation of the Store and not of a window.

- **macOS:** a launch agent inside the app bundle (`Contents/Library/LaunchAgents`), registered with
  `SMAppService`. macOS lists it in Login Items and drops it when the app is deleted; nothing is written to
  `~/Library/LaunchAgents`. To prove before relying on it: registration with an ad-hoc signature, survival of
  an update that swaps the bundle, and that Local Network access is granted to it.
- **Windows:** the service that setup already installs and removes. **Linux:** a systemd user unit owned by
  the .deb. An AppImage runs the Store only while it is open.
- **Fallback everywhere:** if the background item isn't allowed, the app starts the Store as a child process
  and stops it on quit. It's a setting, and the app says which one is in use.
- **Headless computers** run `apparition store serve` and the command line. The web pages stay part of the
  Store and stay web.

Why keep it running with the app closed: agents, automatic updates and a device asking for a build away from
home all need the Store and none need a window. A frozen window can no longer take them down.

## Builds

**Done:** a kept build is matched by content (`service/src/content.rs`): the files that can change the app, the
arguments and the toolchain, whatever the commit or checkout. The update planner and the freshness check use
the same digest. Checked with xrTimer: uncommitted code built in one checkout, then committed and built from
another, took 0.7 s instead of 45 s.

Next:
- Reuse for unsigned builds (a device signs them itself) and Mac apps. Both are still always built.
- A build made in a worktree is offered as an update only if its content is on the branch the device follows.

## Agents

`apparition mcp` becomes the one server, still registered as `apps`. The debugging tools keep their names and
schemas. These are added:

| Tool | What it does | Changes a device |
|---|---|---|
| `status` | The first call: projects, what each device runs, what is behind and why, what expires when, running builds, pending approvals | no |
| `build` | Build a project, by name or folder, and optionally install and launch it. Says when it reused a kept build | if asked |
| `job` | Follow, read the log of, or cancel a build | no |
| `builds` | Kept builds of a project, and what each was made from | no |
| `install` | Put a kept build on a device | yes |
| `update` | What is behind; bring it up to date | if asked |
| `reports` | Crash reports and traces, symbolicated | no |
| `remove` | Uninstall an app or wipe its data | **needs approval** |

Rules:
- **The tools teach themselves.** Every reply that leaves something to do names the next tool and its
  arguments. The server's instructions say to call `status` first and never to call `xcodebuild` or
  `devicectl` for these jobs.
- **Long work returns early.** `build` and `update` wait up to a limit, then return the job's id.
- **Free without asking:** build, install, update, launch, refresh.
- **Approval:** uninstalling, wiping data, revoking certificates and deleting App IDs. The Store holds the
  request, the desktop app shows who asks for what, and only the app's window can answer. No answer means no.
  This guards against mistakes by a well-meaning agent. It isn't a sandbox: a program running as you can
  still run other tools.

## Past seven days, away from home

- Apparition on the device re-signs apps before their profile expires. Free Apple IDs give 7 days, paid
  accounts a year.
- The Store knows every install's expiry, so `status` and the desktop's Home warn before it happens and say
  which device has to be opened.
- **Still unverified:** a refresh over Tailscale with the Mac at home, and the refresh of an app that is due.
  These are the promise of point 2 above, so they get a device test before the redesign ships.

## The desktop app

GPUI, one window, a sidebar. Each page answers one question:

| Page | Question |
|---|---|
| **Home** | What needs me? Approvals, failed builds, apps about to expire, updates |
| **Apps** | What do I build, and is each device current? One row per app, a cell per device |
| **Devices** | What is on this device, how is it signed, can I reach it? Pairing starts here |
| **Activity** | What is building or installing, and what happened? Shows whether you or an agent started it |
| **Debug** | What is running now? Logs, tuning, profile, memory, crash reports |
| **Settings** | Accounts and signing, the Store, the companion, agents, updates |

First run asks for a device, then for a project folder or an app to install, and lands on Home. The Tauri app
stays the shipped one until the new one does everything it does; then it is deleted, with WebView2 and
WebKitGTK.

## Shared by our desktop apps

A public MIT crate, working name `desktop-kit`, used by Apparition, Longwave and later Vergence. It isn't a
RAVE package: RAVE is Swift, this is Rust, and it knows nothing about either app.

- **Shared:** window and sidebar, tray, page and row layouts, status lamps, buttons, forms, progress, logs,
  empty and error states, approval prompts, localisation, single instance, start at login, update banner
  (`signed-update`), logging, the hang watchdog, screenshots for tests.
- **Per app:** a theme of colours, display typeface and corner radius. Apparition keeps its violet and mint
  with Fraunces; Longwave keeps its graphite front panel with amber.
- **Common language:** a lamp means live state and nothing else; one main action per page; every status has
  words beside its colour; every error says what to do; destructive actions name what is lost.
- GPUI is new. Its version is pinned in this one crate, and apps use our components, so a breaking release is
  fixed once.

## Longwave

Assessed 2026-12-27 by reading the code; nothing was run.

1. **Interface first,** against today's named pipe. About 4,600 lines of Electron's main process aren't
   interface (PCVR supervisor, installer, game launcher, updater) and move to a Rust crate with their tests.
   The supervisor is the riskiest part.
2. **Then port part of the backend:** games, then devices and pairing, then the hotspot. This removes the
   107 MB self-contained .NET runtime, but only once all three are done.
3. **Never port C# screen streaming.** Its replacement is the Swift host shared with the Mac and headset,
   which already serves PCVR and the v3 desktop. It first needs window streams, an encoder for non-NVIDIA
   GPUs, and a place in the public installer.
4. **Meanwhile:** .NET 8 is out of support, so move the backend to .NET 10.

PCVR, decided 2026-12-27:

- **The PCVR page joins the public app,** rebuilt natively. The closed-source HTML page goes.
- **CloudXR streaming goes,** on the PC and in the headset. Longwave's own stream is the only PCVR engine, and its
  foveation stays centred. It has to be in the public installer before CloudXR is removed from it.
- **Eyes in VRChat come from the Persona camera,** read on the headset and sent as VRChat's eye tracking. They
  move an avatar's eyes; they never steer foveation. Two headset checks come first: how close the pupils
  read to a real gaze direction, and whether the Persona camera keeps working while the low-latency
  Compositor Services space is open.

## Order

1. Build reuse by content. **Done.**
2. MCP tools and approvals.
3. The Store as a process of its own.
4. `desktop-kit` and the new Apparition app, page by page.
5. Longwave's interface.

**Gate before 4 ships:** GPUI on Windows at 125% and 150% and across two monitors, Japanese input, a screen
reader and the tray menu, tried by hand (`Lab/gpui-trial`). Building goes ahead; replacing the Tauri app
waits for it.
