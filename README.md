# Service Manager

A native Rust service manager with a Next.js/React dashboard. Rust owns process supervision, persistence, and the HTTP API; Next.js produces the static frontend served by the Rust binary.

![Dark Theme UI](https://via.placeholder.com/800x400/111318/00d9ff?text=Service+Manager)

## Features

- 🚀 **Centralized Service Management** - Manage all your Windows services and applications from one place
- 📊 **Real-time Terminal Output** - View live output from each service
- ⚡ **Start/Stop/Restart** - Control each service independently
- 🔄 **Auto-start on Boot** - Configure which services start automatically
- 🛟 **Auto-restart** - Bring a service back on its own when its process dies (see below)
- ✏️ **Inline Editing** - Edit batch file content directly in the UI
- 🌙 **Modern Dark Theme** - Easy on the eyes, beautiful to use
- 💾 **SQLite Database** - Persistent storage for your service configurations

## Quick Start

### Prerequisites

- Rust toolchain and Node.js 22 installed
- npm or yarn

### Installation

1. Clone or navigate to this directory:
   ```bash
   cd C:\jason\dev\service-manager
   ```

2. Install dependencies:
   ```bash
   npm install
   ```

3. Build the frontend and Rust service:
   ```bash
   npm run build
   ```

4. Start the native service:
   ```bash
   npm start
   ```

5. Open http://localhost:4000 in your browser

### Production Mode

For production use (recommended for startup):

```bash
npm run build
npm start
```

## Setting Up Windows Startup

To have Service Manager start automatically when Windows boots:

1. Copy `start-service-manager.bat` to your Windows Startup folder:
   - Press `Win + R`
   - Type `shell:startup` and press Enter
   - Copy the batch file to this folder

2. Remove your old individual startup batch files from the Startup folder

3. Add your services to Service Manager through the UI

## Usage

### Adding a Service

1. Click **"Add Service"** button
2. Enter a name and optional description
3. Set the working directory (if needed)
4. Enter the batch file content or command
5. Set startup order (lower numbers start first)
6. Toggle "Start on boot" if this service should auto-start
7. Click **"Add Service"**

### Managing Services

- **Start**: Click the play button to start a stopped service
- **Stop**: Click the stop button to stop a running service
- **Restart**: Click the restart button to restart a running service
- **View Output**: Click the expand button to see terminal output
- **Open**: Click the service name to open its full screen view: Terminal, Settings and Change log

### Auto-start Configuration

Open a service and toggle its "Auto-start" badge to configure whether it starts automatically when Service Manager launches.

### GPU pinning and the VRAM guard

A service can declare which GPU it uses (`cudaDevice`, e.g. `1` or the dual-GPU mask `0,1`) and how
much free VRAM it needs to start (`minFreeVramMb`). Before a stopped service is started, Service
Manager reads `nvidia-smi` and refuses the start with a 409 if the card does not have
`minFreeVramMb` + 512 MB free, naming the service that is holding it. The guard fails **open** —
no pin, no requirement, or no `nvidia-smi` means the service starts as before.

**A service can give its GPU memory to others (task-3945).** Set `gpuUnloadUrl` on a service that can free its memory
on request, for example `http://127.0.0.1:8141/unload?force=1`. Only a loopback address is accepted. When a start would
be refused for lack of memory, Service Manager sends a `POST` to that address of each running service that is marked and
uses the card that is short, waits up to 15 seconds for the memory, and then decides again. The service that gave way
is not started again while the other one starts (until its port answers, at most 3 minutes) and for 60 seconds after: a
start in that time gets a 409. `GET /api/gpu-yields` lists the services that are held back, with
`until` as null while the other service still starts. A restart of Service Manager forgets the holds. In a profile
switch, the marked services are asked when the memory has not come back after 10 seconds.

**The start command is the source of truth for which GPU a service runs on.** If a command
hard-codes a device — `CUDA_VISIBLE_DEVICES=1`, `--cuda-device 0`, or llama.cpp's `-dev cuda1` —
that pin wins over the registered `cudaDevice`, because it is the card the process actually gets.
Comment lines (`REM`, `::`, `#`) are ignored, and a value that expands a variable
(`CUDA_VISIBLE_DEVICES=%CUDA_DEVICE%`, the pattern ComfyUI uses) is *not* a hard-code — it defers to
the registration, which Service Manager injects as `CUDA_DEVICE`.

Because of that, writing a `cudaDevice` that contradicts a hard-coded pin is rejected with a 409 on
both `PUT /api/services/[id]` and `PUT /api/profiles/[id]/services/[serviceId]`; the two can never
disagree. Services read back `cudaDevice` (effective), `registeredCudaDevice` (stored),
`cudaDeviceSource` (`command` or `profile`) and `cudaDeviceConflict`.

Stopping, starting or `kill-port`-ing a GPU-pinned service also sweeps its cards for processes still
holding VRAM. A leftover process is killed only when its executable is named in that service's own
start command, is specific enough to identify (never a bare `python.exe`/`node.exe`), and is not a
protected PID; anything else that belongs to another registered service is reported, never killed.
Per-process VRAM is unavailable on Windows WDDM, so the report quotes the card's free-memory reading.

Every guard decision — a refused start, a registration/command conflict, a stop performed by a
profile switch, a service the reconciler found dead — is appended to that service's own output, so
the reason is visible where you would look rather than only in the Service Manager console.

## Project Structure

```
service-manager/
├── prisma/
│   ├── schema.prisma      # Database schema
│   └── service-manager.db # SQLite database (created on first run)
├── src/
│   ├── app/
│   │   ├── api/           # API routes
│   │   ├── globals.css    # Global styles
│   │   ├── layout.tsx     # Root layout
│   │   └── page.tsx       # Main page
│   ├── components/        # React components
│   ├── lib/
│   │   ├── db.ts          # Database client
│   │   └── process-manager.ts  # Service process management
│   └── types/             # TypeScript types
├── start-service-manager.bat  # Production startup script
├── start-dev.bat              # Development startup script
└── package.json
```

## What a profile switch does (task-3885)

A switch compares the profile that is left with the profile that comes, and does this with each service:

| Service | Action |
|---|---|
| runs, starts on boot only in the profile that is left | stop |
| runs, and its GPU differs between the two profiles | restart, also when neither profile starts it on boot |
| does not run, starts on boot in the profile that comes | start |
| anything else, such as a service that starts only on request | nothing |

All stops run first, then all restarts, then all starts, so a card is free before a model needs it. A
start waits up to 60 seconds for the memory that `minFreeVramMb` asks for.

A service without a port counts as running while its wrapper process (`service-<id>.bat`) runs. The age
of its log is not used for this.

## Auto-restart (task-1593)

`startOnBoot` fires exactly once — when Service Manager itself boots. The reconciler that
runs every 10 s is deliberately observe-only: it reads the OS's listening ports and writes
the answer into the DB. Nothing ever restarted a service that died at any other moment, so
a service that fell over stayed down until a person noticed. `jasonmcaffee.com` and
`media.jasonmcaffee.com` were both down for about twelve hours that way.

**Auto-restart** is the missing half. It is per service and per run profile, sitting on the
same override row as `startOnBoot`, and it is off by default.

| Fact | Where it lives | What sets it |
|---|---|---|
| "this profile wants the service resurrected" | `RunProfileService.autoRestart` | the Auto-restart toggle in the service view |
| "the box currently wants it running" | `Service.desiredStatus` | `running` on any start/restart, or the moment it is observed listening; `stopped` on a deliberate stop |

The reconciler restarts a service only when **both** are true, so **pressing Stop keeps a
service stopped** — as does a profile switch and a deploy's stop/start, since all of them
go through `stopService`. The desired status is re-read at the moment of decision, so a
Stop that lands mid-tick still wins. Attempts back off 5s → 15s → 30s → 1m → 2m → 5m and
the counter resets once the service has stayed up for two minutes. An auto-restart is the
same guarded start the Start button performs, VRAM admission included.

A service without a port is restarted at most every 30 minutes, counted from the last line in its log.

The boot-retry sweep respects `desiredStatus` too: it exists to retry a start that *failed*,
not to undo a Stop somebody made in the minutes after a manager boot.

### Reading what happened to a service

Every start truncates the service's run log, which used to erase the note explaining the
death that preceded it. Service-Manager-authored notes are therefore also appended to a
durable per-service history at `%TEMP%\service-manager\logs\service-<id>.events.log`, which
nothing truncates. The newest entries are returned by `GET /api/services/[id]/output` as
`events` and shown in the collapsible **Service Manager events** strip on the service's Terminal tab. A process
that exits now says so there, with its exit code and whether Service Manager asked it to
stop — the difference between "you stopped it" and "it died on you".

## API Endpoints

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/services` | List all services |
| POST | `/api/services` | Create a new service |
| GET | `/api/services/[id]` | Get a single service |
| PUT | `/api/services/[id]` | Update a service |
| DELETE | `/api/services/[id]` | Delete a service |
| POST | `/api/services/[id]/control` | Start/Stop/Restart a service |
| GET | `/api/services/[id]/output` | Get service output |
| DELETE | `/api/services/[id]/output` | Clear service output |
| POST | `/api/services/startup` | Start all auto-start services |
| GET | `/api/gpu-yields` | The services that gave their GPU memory to another one and may not start yet |

## Tech Stack

- **Frontend**: Next.js 14, React 18, Tailwind CSS
- **Backend**: Rust, Axum, Tokio, and rusqlite
- **Database**: SQLite through rusqlite
- **Process Management**: Native Rust process and listener supervision
- **Icons**: Lucide React

## License

MIT
