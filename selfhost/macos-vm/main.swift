// The anisette VM's runner: creates, installs and runs one macOS 26 VM bundle with Virtualization.framework.
// The desktop app and `apparition vm` drive it (core/src/vm.rs); it ships in Apparition.app as `apparition-vm`.
// See README.md for the commands and what was measured.
import AppKit
import Foundation
import Network
import ScreenCaptureKit
import Vision
@preconcurrency import Virtualization

func fail(_ msg: String) -> Never {
    FileHandle.standardError.write(Data((msg + "\n").utf8))
    exit(1)
}

struct Bundle_ {
    let dir: URL
    var disk: URL { dir.appendingPathComponent("disk.img") }
    var aux: URL { dir.appendingPathComponent("aux.img") }
    var hwModel: URL { dir.appendingPathComponent("hardware-model") }
    var machineID: URL { dir.appendingPathComponent("machine-identifier") }
    var profileFile: URL { dir.appendingPathComponent("profile") }
}

/// What a bundle is for. `anisette` is the original and the default: the Mac's anisette VM, macOS 26.6.2, trimmed, 1.5 to
/// 2 GiB. `ci` is a build machine for a CI runner (a stock macOS 27, 3 GiB, 4 CPUs) that is cloned (`cp -c` of the bundle)
/// for each job. A bundle records its profile when it is made (`APPARITION_VM_PROFILE=ci vm create ...`) and keeps it, so
/// each profile has its own verified builds and sizes and never widens the other's.
struct Profile {
    let name: String
    let majorVersion: Int
    let verifiedBuilds: [String]
    let memoryMB: Int
    let cpus: Int
    /// A bundle with no network device at all (not one whose link is merely detached: a NAT attachment starts the host's
    /// vmnet bridge and mDNSResponder's port 53 even for a moment). Its only way in or out is the two job shares (`--share-in`,
    /// `--share-out`), which only an isolated profile may carry, so the anisette VM's configuration never changes.
    let isolated: Bool

    static let anisette = Profile(name: "anisette", majorVersion: 26, verifiedBuilds: ["25G83"],  // macOS 26.6.2
                                  memoryMB: ProcessInfo.processInfo.physicalMemory <= 9 << 30 ? 1536 : 2048, cpus: 2, isolated: false)
    static let ci = Profile(name: "ci", majorVersion: 27, verifiedBuilds: ["26B131"],  // macOS 27.2.1
                            memoryMB: 3072, cpus: 4, isolated: true)

    static func named(_ name: String) -> Profile {
        switch name {
        case "anisette": return anisette
        case "ci": return ci
        default: fail("unknown profile \(name) (anisette or ci)")
        }
    }

    /// The profile a made bundle recorded; bundles from before profiles existed are anisette bundles.
    static func of(_ b: Bundle_) -> Profile {
        guard let text = try? String(contentsOf: b.profileFile, encoding: .utf8) else { return anisette }
        return named(text.trimmingCharacters(in: .whitespacesAndNewlines))
    }
}

/// How big one VM is, kept in the bundle's config.json so it stays the same between boots. The
/// APPARITION_VM_MEMORY_MB / _CPUS / _DISPLAY=WxH / _PPI environment variables override it, for experiments.
struct VMSettings: Codable {
    var memoryMB: Int
    var cpus: Int
    var displayWidth: Int
    var displayHeight: Int
    var ppi: Int
    /// The virtual sound device. Off for the appliance: with it attached, coreaudiod in the guest grows by hundreds of MB.
    var audio: Bool
    /// `serve`: the host loopback port of the anisette front door (6970 when absent).
    var anisettePort: Int?
    /// `serve`: suspend the VM after this many seconds without an anisette connection (300 when absent, 0 never).
    var idleSuspendSeconds: Int?

    var frontDoorPort: UInt16 { UInt16(clamping: anisettePort ?? 6970) }
    var idleSeconds: TimeInterval { TimeInterval(idleSuspendSeconds ?? 300) }

    /// The appliance needs 1.5 GiB: macOS 26 doesn't boot in 1.25 GiB, and once its desktop services are trimmed
    /// (appliance-trim.sh) 1.5 GiB runs with no swap. A Mac with 8 GB gets that floor, one with more gets headroom.
    static func defaults(_ profile: Profile = .anisette) -> VMSettings {
        return VMSettings(memoryMB: profile.memoryMB, cpus: profile.cpus, displayWidth: 1920, displayHeight: 1200, ppi: 144, audio: false,
                          anisettePort: 6970, idleSuspendSeconds: 300)
    }

    static func url(_ b: Bundle_) -> URL { b.dir.appendingPathComponent("config.json") }

    static func load(_ b: Bundle_) -> VMSettings {
        var settings = defaults(Profile.of(b))
        if let data = try? Data(contentsOf: url(b)) {
            guard let saved = try? JSONDecoder().decode(VMSettings.self, from: data) else { fail("unreadable \(url(b).path)") }
            settings = saved
        }
        let env = ProcessInfo.processInfo.environment
        if let value = env["APPARITION_VM_MEMORY_MB"].flatMap(Int.init) { settings.memoryMB = value }
        if let value = env["APPARITION_VM_CPUS"].flatMap(Int.init) { settings.cpus = value }
        if let value = env["APPARITION_VM_PPI"].flatMap(Int.init) { settings.ppi = value }
        if let value = env["APPARITION_VM_IDLE_SUSPEND"].flatMap(Int.init) { settings.idleSuspendSeconds = value }
        if let size = env["APPARITION_VM_DISPLAY"]?.split(separator: "x").compactMap({ Int($0) }), size.count == 2 {
            settings.displayWidth = size[0]; settings.displayHeight = size[1]
        }
        return settings
    }

    func save(_ b: Bundle_) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        try encoder.encode(self).write(to: Self.url(b), options: .atomic)
    }
}

/// The two host directories a job VM sees, as one virtiofs device the guest mounts by itself under
/// `/Volumes/My Shared Files/`: `in` (read-only: the job's source and tools) and `out` (writable: its results). The host
/// treats `out` as hostile and never executes anything from it.
struct JobShares {
    let input: URL
    let output: URL
}

func makeConfig(_ b: Bundle_, hardwareModel: VZMacHardwareModel, machineID: VZMacMachineIdentifier,
                aux: VZMacAuxiliaryStorage, network: Bool = false, settings: VMSettings,
                profile: Profile = .anisette, shares: JobShares? = nil) throws -> VZVirtualMachineConfiguration {
    let c = VZVirtualMachineConfiguration()
    let platform = VZMacPlatformConfiguration()
    platform.hardwareModel = hardwareModel
    platform.machineIdentifier = machineID
    platform.auxiliaryStorage = aux
    c.platform = platform
    let statusDirectory = b.dir.appendingPathComponent("guest-status")
    try FileManager.default.createDirectory(at: statusDirectory, withIntermediateDirectories: true)
    c.socketDevices = [VZVirtioSocketDeviceConfiguration()]
    c.bootLoader = VZMacOSBootLoader()
    c.cpuCount = max(settings.cpus, VZVirtualMachineConfiguration.minimumAllowedCPUCount)
    c.memorySize = UInt64(settings.memoryMB) << 20
    print("config: \(c.cpuCount) cpus, \(c.memorySize >> 20) MiB")

    let disk = try VZDiskImageStorageDeviceAttachment(url: b.disk, readOnly: false)
    c.storageDevices = [VZVirtioBlockDeviceConfiguration(attachment: disk)]

    if profile.isolated {
        c.networkDevices = []
    } else {
        let net = VZVirtioNetworkDeviceConfiguration()
        let addressFile = b.dir.appendingPathComponent("mac-address")
        if FileManager.default.fileExists(atPath: addressFile.path) {
            let text = try String(contentsOf: addressFile, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
            guard let address = VZMACAddress(string: text) else { fail("invalid saved MAC address") }
            net.macAddress = address
        } else {
            try net.macAddress.string.write(to: addressFile, atomically: true, encoding: .utf8)
        }
        net.attachment = VZNATNetworkDeviceAttachment()
        c.networkDevices = [net]
    }

    if let shares {
        guard profile.isolated else { fail("job shares are only for the ci profile") }
        let device = VZVirtioFileSystemDeviceConfiguration(tag: VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag)
        device.share = VZMultipleDirectoryShare(directories: [
            "in": VZSharedDirectory(url: shares.input, readOnly: true),
            "out": VZSharedDirectory(url: shares.output, readOnly: false),
        ])
        c.directorySharingDevices = [device]
    }

    let gfx = VZMacGraphicsDeviceConfiguration()
    gfx.displays = [VZMacGraphicsDisplayConfiguration(widthInPixels: settings.displayWidth, heightInPixels: settings.displayHeight,
                                                      pixelsPerInch: settings.ppi)]
    c.graphicsDevices = [gfx]

    c.keyboards = [VZMacKeyboardConfiguration()]
    c.pointingDevices = [VZMacTrackpadConfiguration()]

    if settings.audio {
        let audio = VZVirtioSoundDeviceConfiguration()
        let out = VZVirtioSoundDeviceOutputStreamConfiguration()
        out.sink = VZHostAudioOutputStreamSink()
        audio.streams = [out]
        c.audioDevices = [audio]
    }

    try c.validate()
    return c
}

// MARK: install

/// The restore images each profile has been verified with, end to end. The anisette profile's is install, recovery
/// automation, trim and Apple accepting the anisette (core/src/vm.rs pins the download of its image); the ci profile's is
/// install, a manual first boot and the CI job's own test run. APPARITION_VM_ALLOW_UNVERIFIED=1 lets any other build of the
/// profile's macOS through, for trying the next one.
func checkVerified(_ image: VZMacOSRestoreImage, _ profile: Profile) {
    guard image.operatingSystemVersion.majorVersion == profile.majorVersion else {
        fail("the \(profile.name) profile supports only macOS \(profile.majorVersion)")
    }
    guard profile.verifiedBuilds.contains(image.buildVersion) || ProcessInfo.processInfo.environment["APPARITION_VM_ALLOW_UNVERIFIED"] == "1" else {
        fail("macOS build \(image.buildVersion) hasn't been verified with the \(profile.name) profile (verified: \(profile.verifiedBuilds.joined(separator: ", "))); APPARITION_VM_ALLOW_UNVERIFIED=1 tries it anyway")
    }
}

func create(ipsw: URL, dir: URL, diskGB: Int) async throws {
    let b = Bundle_(dir: dir)
    let profile = Profile.named(ProcessInfo.processInfo.environment["APPARITION_VM_PROFILE"] ?? "anisette")
    guard diskGB >= 40, diskGB <= 1024 else { fail("diskGB must be 40...1024") }
    guard !FileManager.default.fileExists(atPath: dir.path) else { fail("bundle already exists; refusing to overwrite") }
    print("loading restore image…")
    let image = try await VZMacOSRestoreImage.image(from: ipsw)
    print("image version \(image.operatingSystemVersion) build \(image.buildVersion) supported=\(image.isSupported)")
    guard let req = image.mostFeaturefulSupportedConfiguration else {
        fail("host can't run this image (no supported configuration)")
    }
    checkVerified(image, profile)
    try FileManager.default.createDirectory(at: dir.deletingLastPathComponent(), withIntermediateDirectories: true)
    guard mkdir(dir.path, 0o700) == 0 else { fail("could not create a new bundle; refusing to overwrite") }
    try profile.name.write(to: b.profileFile, atomically: true, encoding: .utf8)
    try image.buildVersion.write(to: dir.appendingPathComponent("restore-build"), atomically: true, encoding: .utf8)
    let hw = req.hardwareModel
    let mid = VZMacMachineIdentifier()
    try hw.dataRepresentation.write(to: b.hwModel)
    try mid.dataRepresentation.write(to: b.machineID)

    // sparse disk image
    let fd = open(b.disk.path, O_RDWR | O_CREAT | O_EXCL, 0o600)
    guard fd >= 0, ftruncate(fd, off_t(diskGB) * 1024 * 1024 * 1024) == 0 else { fail("disk create failed") }
    close(fd)

    let aux = try VZMacAuxiliaryStorage(creatingStorageAt: b.aux, hardwareModel: hw, options: [.allowOverwrite])
    let settings = VMSettings.defaults(profile)
    try settings.save(b)
    _ = try makeConfig(b, hardwareModel: hw, machineID: mid, aux: aux, settings: settings, profile: profile)
    print("CREATED \(dir.path)")
}

func configuration(_ dir: URL, network: Bool = false, minimumMemoryMB: Int = 0, shares: JobShares? = nil) throws -> VZVirtualMachineConfiguration {
    let b = Bundle_(dir: dir)
    var settings = VMSettings.load(b)
    settings.memoryMB = max(settings.memoryMB, minimumMemoryMB)
    guard let hw = VZMacHardwareModel(dataRepresentation: try Data(contentsOf: b.hwModel)),
          let mid = VZMacMachineIdentifier(dataRepresentation: try Data(contentsOf: b.machineID))
    else { fail("bad bundle") }
    return try makeConfig(b, hardwareModel: hw, machineID: mid,
                          aux: VZMacAuxiliaryStorage(url: b.aux), network: network, settings: settings,
                          profile: Profile.of(b), shares: shares)
}

@MainActor func install(ipsw: URL, dir: URL) async throws {
    let image = try await VZMacOSRestoreImage.image(from: ipsw)
    checkVerified(image, Profile.of(Bundle_(dir: dir)))
    guard !FileManager.default.fileExists(atPath: dir.appendingPathComponent("installed").path) else {
        fail("already installed; refusing to erase this VM")
    }
    let expected = try String(contentsOf: dir.appendingPathComponent("restore-build"), encoding: .utf8)
    guard image.buildVersion == expected else { fail("IPSW build differs from the bundle's restore image") }
    let lock = open(dir.appendingPathComponent(".lock").path, O_RDWR | O_CREAT, 0o600)
    guard lock >= 0, flock(lock, LOCK_EX | LOCK_NB) == 0 else { fail("bundle is already in use") }
    defer { close(lock) }
    // Restoring the OS is the one heavy step: give it 4 GiB, whatever the finished appliance uses.
    let config = try configuration(dir, minimumMemoryMB: 4096)

    let vm = VZVirtualMachine(configuration: config)
    let installer = VZMacOSInstaller(virtualMachine: vm, restoringFromImageAt: ipsw)
    let obs = installer.progress.observe(\.fractionCompleted, options: [.new]) { p, _ in
        print(String(format: "install %.1f%%", p.fractionCompleted * 100))
    }
    print("installing…")
    try await withCheckedThrowingContinuation { (k: CheckedContinuation<Void, Error>) in
        DispatchQueue.main.async {
            installer.install { r in
                switch r { case .success: k.resume(); case .failure(let e): k.resume(throwing: e) }
            }
        }
    }
    obs.invalidate()
    try Data().write(to: dir.appendingPathComponent("installed"))
    print("INSTALL OK")
}

// MARK: run

final class Delegate: NSObject, VZVirtualMachineDelegate, NSApplicationDelegate {
    weak var machine: Machine?
    /// Only the current VM stopping ends the runner; one stopped to suspend it was let go of first.
    func current(_ vm: VZVirtualMachine) -> Bool { MainActor.assumeIsolated { machine?.vm === vm } }
    func guestDidStop(_ vm: VZVirtualMachine) {
        guard current(vm) else { return }
        print("guest stopped"); exit(0)
    }
    func virtualMachine(_ vm: VZVirtualMachine, didStopWithError e: Error) {
        guard current(vm) else { return }
        print("stopped with error: \(e)"); exit(2)
    }
    func virtualMachine(_ vm: VZVirtualMachine, networkDevice: VZNetworkDevice, attachmentWasDisconnectedWithError error: Error) {
        print("NETWORK ERROR: \(error)")
    }
    /// False for a VM whose window lives off screen (the appliance, a background job VM): hiding the window it was shown
    /// in must not end the run.
    var quitWhenWindowCloses = true
    func applicationShouldTerminateAfterLastWindowClosed(_ app: NSApplication) -> Bool { quitWhenWindowCloses }
    /// Logging out, restarting or shutting the Mac down sends this app the quit event, as closing its window does:
    /// the VM is saved first, so the next start resumes it instead of booting it cold.
    func applicationShouldTerminate(_ app: NSApplication) -> NSApplication.TerminateReply {
        MainActor.assumeIsolated {
            guard let machine else { return .terminateNow }
            Task { await machine.quit("asked to quit") { app.reply(toApplicationShouldTerminate: true) } }
            return .terminateLater
        }
    }
}

/// Turns closing the window into hiding it.
final class WindowCloser: NSObject, NSWindowDelegate {
    let hide: () -> Void
    init(hide: @escaping () -> Void) { self.hide = hide }
    func windowShouldClose(_ sender: NSWindow) -> Bool { hide(); return false }
}

struct RunnerError: LocalizedError {
    let errorDescription: String?
    init(_ text: String) { errorDescription = text }
}

/// The VM across suspends. Suspending pauses the VM, saves its memory and devices to `suspended.vzvmsave` in the bundle
/// and stops it, which gives its memory back to the host (a 1.5 GiB guest saves in a few seconds). Resuming makes a new
/// VZVirtualMachine from the same configuration and restores that file. The file only matches the disk as it was when it
/// was saved, so it is deleted the moment it has been restored, and a cold boot deletes it first.
@MainActor final class Machine {
    enum Phase: String { case starting, running, suspending, suspended, resuming }

    let dir: URL
    let configuration: VZVirtualMachineConfiguration
    let network: Bool
    let delegate: Delegate
    let statusListener: VZVirtioSocketListener
    weak var view: VZVirtualMachineView?
    private(set) var vm: VZVirtualMachine?
    private(set) var phase = Phase.starting
    /// The current VM's NAT attachment, kept so `network-off` can be undone.
    private(set) var attachment: VZNetworkDeviceAttachment?
    private(set) var suspendedAt: Date?
    /// Called each time the VM runs again after starting, resuming or a failed suspend.
    var onRunning: ((_ resumedAfter: TimeInterval?) -> Void)?
    private var waiters: [CheckedContinuation<Void, Error>] = []
    /// Why this VM can't be saved, if it can't: a configuration VZ can't save, or recoveryOS (which is never resumed).
    var unsaveable: String?
    /// Its window is on screen for someone to use (`show`): the idle suspend leaves it running meanwhile.
    var attended = false
    private var quitting = false

    nonisolated static func savedState(_ dir: URL) -> URL { dir.appendingPathComponent("suspended.vzvmsave") }
    var savedState: URL { Self.savedState(dir) }

    init(dir: URL, configuration: VZVirtualMachineConfiguration, network: Bool, delegate: Delegate, statusListener: VZVirtioSocketListener) {
        self.dir = dir
        self.configuration = configuration
        self.network = network
        self.delegate = delegate
        self.statusListener = statusListener
        delegate.machine = self
    }

    private func make() -> VZVirtualMachine {
        let vm = VZVirtualMachine(configuration: configuration)
        vm.delegate = delegate
        (vm.socketDevices.first as? VZVirtioSocketDevice)?.setSocketListener(statusListener, forPort: 3939)
        attachment = vm.networkDevices.first?.attachment
        self.vm = vm
        view?.virtualMachine = vm
        return vm
    }

    /// A cold boot. A saved state is discarded first: once this boot writes to the disk, it would no longer match.
    func boot(recovery: Bool) throws {
        try? FileManager.default.removeItem(at: savedState)
        let bootID = dir.appendingPathComponent("guest-status/boot-id")
        try UUID().uuidString.write(to: bootID, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: bootID.path)
        phase = .starting
        let vm = make()
        let options = VZMacOSVirtualMachineStartOptions()
        options.startUpFromMacOSRecovery = recovery
        vm.start(options: options) { [self] error in
            if let error { fail("start failed: \(error)") }
            if !network { vm.networkDevices.first?.attachment = nil }
            print("VM STARTED")
            becameRunning(resumedAfter: nil)
        }
    }

    /// Resumes from the saved state. False when there is none or it can't be used; the caller then boots.
    func restore() async -> Bool {
        guard FileManager.default.fileExists(atPath: savedState.path) else { return false }
        phase = .resuming
        let started = Date()
        let vm = make()
        do {
            try await vm.restoreMachineStateFrom(url: savedState)
            // From here on the guest writes to the disk, so this state must never be restored again.
            try FileManager.default.removeItem(at: savedState)
            try await vm.resume()
        } catch {
            // A state this runner or this macOS can't resume (a new runner's devices, a host update): one cold boot,
            // and the VM goes on as before. A machine that restored and then failed to resume is stopped first, so
            // the boot is the only one with the disk.
            print("RESTORE FAILED: \(error.localizedDescription); booting instead")
            try? FileManager.default.removeItem(at: savedState)
            if vm.canStop { try? await vm.stop() }
            if self.vm === vm { self.vm = nil; view?.virtualMachine = nil }
            return false
        }
        if !network { vm.networkDevices.first?.attachment = nil }
        print(String(format: "VM RESUMED in %.1f s", -started.timeIntervalSinceNow))
        // For a moment after a restore the guest's vsock resets its connections: one made then is accepted on this side
        // and dead on the guest's. Setting the clock is retried until it goes through, and only then are requests carried
        // over, so none of them hits that moment either. A guest without guest-bridge gives up after five seconds.
        let clockStarted = Date()
        var reply = ""
        for _ in 0..<25 {
            reply = await setGuestClock(vm)
            if reply == "ok" { break }
            try? await Task.sleep(nanoseconds: 200_000_000)
        }
        print(reply == "ok" ? String(format: "guest clock set (%.1f s)", -clockStarted.timeIntervalSinceNow) : "GUEST CLOCK: \(reply)")
        becameRunning(resumedAfter: suspendedAt.map { -$0.timeIntervalSinceNow })
        return true
    }

    func suspend() async throws {
        guard phase == .running, let vm, vm.state == .running else { throw RunnerError("the VM isn't running") }
        if let unsaveable { throw RunnerError("this VM can't be suspended: \(unsaveable)") }
        phase = .suspending
        let started = Date()
        let partial = dir.appendingPathComponent("suspended.vzvmsave.partial")
        do {
            try await vm.pause()
            try? FileManager.default.removeItem(at: partial)
            try await vm.saveMachineStateTo(url: partial)
            // Only a complete file gets the name a restore looks for.
            try FileManager.default.moveItem(at: partial, to: savedState)
        } catch {
            try? FileManager.default.removeItem(at: partial)
            if vm.state == .paused { try? await vm.resume() }
            becameRunning(resumedAfter: nil)
            throw error
        }
        let size = ((try? FileManager.default.attributesOfItem(atPath: savedState.path))?[.size] as? Int) ?? 0
        self.vm = nil
        view?.virtualMachine = nil
        attachment = nil
        do { try await vm.stop() } catch { print("STOP AFTER SAVE: \(error.localizedDescription)") }
        phase = .suspended
        suspendedAt = Date()
        print(String(format: "VM SUSPENDED in %.1f s (%d MB saved)", -started.timeIntervalSinceNow, size >> 20))
        if quitting {
            let stranded = waiters
            waiters = []
            stranded.forEach { $0.resume(throwing: RunnerError("the runner is stopping")) }
        } else if !waiters.isEmpty { wake() }
    }

    /// Every way of stopping the runner ends here (the quit event macOS sends at logout and shutdown, SIGTERM, the
    /// window closed, the `quit` control operation): the VM is saved first, so the next start resumes it in a second
    /// instead of booting it cold for a minute. A suspend or a resume under way is waited for; a VM that can't be saved
    /// just stops. `then` ends the process (by default, exit).
    func quit(_ why: String, then: (() -> Void)? = nil) async {
        let finish = then ?? { exit(0) }
        guard !quitting else { return }
        quitting = true
        let deadline = Date().addingTimeInterval(60)
        while [.starting, .resuming, .suspending].contains(phase), Date() < deadline {
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        if phase == .running, unsaveable == nil {
            do { try await suspend(); print("QUIT (\(why)): saved") } catch { print("QUIT (\(why)): NOT SAVED: \(error.localizedDescription)") }
        } else {
            print("QUIT (\(why)): \(phase == .suspended ? "already saved" : "nothing to save (\(unsaveable ?? phase.rawValue))")")
        }
        finish()
    }

    /// The Mac is going to sleep: suspend now rather than freeze the guest with its clock and connections. The next
    /// request after the wake resumes it and sets its clock.
    func hostWillSleep() async {
        guard phase == .running, unsaveable == nil, !quitting else { return }
        do { try await suspend(); print("host sleeps: suspended") } catch { print("SUSPEND BEFORE SLEEP FAILED: \(error.localizedDescription)") }
    }

    /// Returns once the VM runs, resuming it first (or booting it, if its saved state can't be used).
    func running() async throws {
        if phase == .running { return }
        if quitting { throw RunnerError("the runner is stopping") }
        try await withCheckedThrowingContinuation { (k: CheckedContinuation<Void, Error>) in
            waiters.append(k)
            if phase == .suspended { wake() }
        }
    }

    private func wake() {
        phase = .resuming
        Task {
            if await restore() { return }
            do { try boot(recovery: false) } catch { fail("boot failed: \(error)") }
        }
    }

    private func becameRunning(resumedAfter: TimeInterval?) {
        phase = .running
        let ready = waiters
        waiters = []
        ready.forEach { $0.resume() }
        onRunning?(resumedAfter)
    }

    /// A vsock connection to `port` in the guest, resuming the VM first. A guest that is still booting refuses until
    /// guest-bridge listens, which is retried for two minutes.
    func connect(port: UInt32) async throws -> VZVirtioSocketConnection {
        let deadline = Date().addingTimeInterval(120)
        while true {
            try await running()
            if let device = vm?.socketDevices.first as? VZVirtioSocketDevice {
                do { return try await device.connect(toPort: port) } catch { if Date() > deadline { throw error } }
            }
            try await Task.sleep(nanoseconds: 500_000_000)
        }
    }

    /// A restored guest's clock stood still for as long as it was suspended, and anisette carries the client's time:
    /// guest-bridge sets the clock from the host's before anything else reaches the guest.
    @discardableResult func setGuestClock(_ vm: VZVirtualMachine) async -> String {
        guard let device = vm.socketDevices.first as? VZVirtioSocketDevice else { return "no vsock device" }
        do {
            let connection = try await device.connect(toPort: 6971)
            let fd = connection.fileDescriptor
            let reply = await Task.detached { () -> String in
                var timeout = timeval(tv_sec: 1, tv_usec: 0)
                setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
                setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
                var now = timeval()
                gettimeofday(&now, nil)
                let line = Array("\(now.tv_sec).\(String(format: "%06d", Int(now.tv_usec)))\n".utf8)
                guard write(fd, line, line.count) == line.count else { return "send failed" }
                // The reply is a line, which may arrive in pieces.
                var reply = [UInt8](), byte: UInt8 = 0
                while reply.count < 64, read(fd, &byte, 1) == 1, byte != 10 { reply.append(byte) }
                return String(decoding: reply, as: UTF8.self)
            }.value
            connection.close()
            return reply.isEmpty ? "no reply" : reply
        } catch { return error.localizedDescription }
    }
}

/// Copies both ways between two sockets until both sides have finished. A side that goes quiet for two minutes (an
/// idle keep-alive connection), or ten seconds after the other side finished, is closed, so the idle clock can run.
func pump(_ a: Int32, _ b: Int32) {
    var fds = [pollfd(fd: a, events: Int16(POLLIN), revents: 0), pollfd(fd: b, events: Int16(POLLIN), revents: 0)]
    var buffer = [UInt8](repeating: 0, count: 65536)
    var open = 2
    while open > 0 {
        let ready = poll(&fds, 2, open == 2 ? 120_000 : 10_000)
        if ready == 0 { return }
        if ready < 0 { if errno == EINTR { continue }; return }
        for i in 0..<2 where fds[i].fd >= 0 && fds[i].revents & Int16(POLLIN | POLLHUP | POLLERR) != 0 {
            let from = i == 0 ? a : b, to = i == 0 ? b : a
            let count = read(from, &buffer, buffer.count)
            if count < 0 && errno == EINTR { continue }
            if count <= 0 {
                shutdown(to, SHUT_WR)
                fds[i].fd = -1
                open -= 1
                continue
            }
            var sent = 0
            while sent < count {
                let n = buffer.withUnsafeBytes { write(to, $0.baseAddress! + sent, count - sent) }
                if n < 0 && errno == EINTR { continue }
                if n <= 0 { return }
                sent += n
            }
        }
    }
}

/// `serve`: the appliance's anisette on host loopback. Each connection is carried over vsock to guest-bridge (vsock
/// 6970, which hands it to the guest's own `apparition anisette serve` on the guest's loopback), so nothing in the guest
/// listens on a network. The door also keeps the idle clock: the VM is suspended after a quiet period and resumed by the
/// next connection, which waits for it.
final class FrontDoor: @unchecked Sendable {
    let port: UInt16
    private let listener: Int32
    private let lock = NSLock()
    private var open = 0
    private var lastUsed = Date()

    init(port: UInt16) throws {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        var yes: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
        }
        guard fd >= 0, bound == 0, listen(fd, 16) == 0 else {
            if fd >= 0 { close(fd) }
            throw RunnerError("can't listen on 127.0.0.1:\(port): \(String(cString: strerror(errno)))")
        }
        listener = fd
        self.port = port
    }

    /// Seconds since the last connection ended, or nil while one is open.
    func idle() -> TimeInterval? {
        lock.lock(); defer { lock.unlock() }
        return open > 0 ? nil : -lastUsed.timeIntervalSinceNow
    }

    func touch() { lock.lock(); lastUsed = Date(); lock.unlock() }

    func start(_ machine: Machine) {
        Thread.detachNewThread { [self] in
            while true {
                let client = accept(listener, nil, nil)
                if client < 0 {
                    if errno == EINTR || errno == ECONNABORTED { continue }
                    print("FRONT DOOR: accept failed: \(String(cString: strerror(errno)))"); return
                }
                var yes: Int32 = 1
                setsockopt(client, SOL_SOCKET, SO_NOSIGPIPE, &yes, socklen_t(MemoryLayout<Int32>.size))
                lock.lock(); open += 1; lock.unlock()
                Task { @MainActor in await self.carry(client, machine) }
            }
        }
    }

    @MainActor private func carry(_ client: Int32, _ machine: Machine) async {
        do {
            let connection = try await machine.connect(port: 6970)
            let guest = connection.fileDescriptor
            DispatchQueue.global(qos: .userInitiated).async {
                pump(client, guest)
                close(client)
                DispatchQueue.main.async { connection.close(); self.finished() }
            }
        } catch {
            print("FRONT DOOR: \(error.localizedDescription)")
            close(client)
            finished()
        }
    }

    private func finished() { lock.lock(); open -= 1; lastUsed = Date(); lock.unlock() }
}

// A listener belongs to this VM's vsock device; another VM cannot impersonate it.
final class GuestChannel: @unchecked Sendable {
    // POSIX I/O happens off the VM queue; VZ connection.close stays on the main queue.
    let connection: VZVirtioSocketConnection
    init(_ connection: VZVirtioSocketConnection) { self.connection = connection }
}
final class GuestStatus: NSObject, VZVirtioSocketListenerDelegate, @unchecked Sendable {
    let directory: URL
    private let lock = NSLock()
    private var command: UInt8 = 78
    init(directory: URL) { self.directory = directory }
    func requestShutdown() { lock.lock(); command = 83; lock.unlock() }
    func listener(_ listener: VZVirtioSocketListener, shouldAcceptNewConnection connection: VZVirtioSocketConnection,
                  from socketDevice: VZVirtioSocketDevice) -> Bool {
        let channel = GuestChannel(connection)
        let fd = connection.fileDescriptor
        DispatchQueue.global(qos: .utility).async { [self, channel] in
            defer { DispatchQueue.main.async { channel.connection.close() } }
            var timeout = timeval(tv_sec: 5, tv_usec: 0)
            setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
            var data = Data()
            var buffer = [UInt8](repeating: 0, count: 1024)
            while data.count < 8192 {
                let count = read(fd, &buffer, buffer.count)
                if count <= 0 { break }
                data.append(contentsOf: buffer.prefix(count))
                if data.contains(10) { break }
            }
            guard data.count < 8192,
                  var report = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
                  let boot = try? String(contentsOf: directory.appendingPathComponent("boot-id"), encoding: .utf8) else { return }
            report["boot"] = boot
            guard let encoded = try? JSONSerialization.data(withJSONObject: report) else { return }
            try? encoded.write(to: directory.appendingPathComponent("report.json"), options: .atomic)
            lock.lock(); var reply = command; command = 78; lock.unlock()
            _ = write(fd, &reply, 1)
        }
        return true
    }
}

// Host-only lifecycle control. It does not inject input or execute guest code.
// Bind to loopback and require a per-run token kept in a mode-600 bundle file.
final class ControlServer {
    let listener: NWListener
    let machine: Machine
    /// nil while the VM is suspended.
    var vm: VZVirtualMachine? { MainActor.assumeIsolated { machine.vm } }
    weak var view: VZVirtualMachineView?
    var guestStatus: GuestStatus?
    var frontDoor: FrontDoor?
    let recovery: Bool
    /// The ci profile's guest has no guest-status daemon to ask, so a clean shutdown is the power button (macOS asks "Are you sure?", so
    /// the runner answers it; the guest then shuts down as from the Apple menu, closing apps and flushing the disk).
    var powerButtonShutdown = false
    let token = UUID().uuidString
    let file: URL
    let dir: URL
    init(machine: Machine, dir: URL, recovery: Bool) throws {
        self.machine = machine
        self.dir = dir
        self.recovery = recovery
        file = dir.appendingPathComponent("control.json")
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        listener = try NWListener(using: parameters)
        listener.stateUpdateHandler = { [weak self] state in
            guard let self, case .ready = state, let port = self.listener.port else { return }
            do {
                let data = try JSONSerialization.data(withJSONObject: ["port": Int(port.rawValue), "token": self.token])
                try data.write(to: self.file, options: .atomic)
                try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: self.file.path)
            } catch { fail("control endpoint: \(error)") }
        }
        listener.newConnectionHandler = { [weak self] connection in
            connection.start(queue: .main)
            self?.receive(connection, data: Data())
        }
        listener.start(queue: .main)
    }
    enum InputError: LocalizedError {
        case invalid, noKeyboard
        var errorDescription: String? {
            self == .noKeyboard ? "this macOS has no way to type into the VM from a background window" : nil
        }
    }
    /// A clean shutdown request: the guest-status daemon's next poll, or the power button for a profile without one.
    @MainActor func askForShutdown() {
        guestStatus?.requestShutdown()
        if powerButtonShutdown, let vm, vm.state == .running {
            do { try vm.requestStop() } catch { print("POWER BUTTON: \(error.localizedDescription)"); return }
            // macOS answers the button with "Are you sure you want to shut down your computer now?" and waits; Return is
            // its default button (Shut Down). Without the dialog (a login window, say) a Return does nothing.
            DispatchQueue.main.asyncAfter(deadline: .now() + 4) { [weak self] in
                guard let self, let vm = self.vm, vm.state == .running else { return }
                try? self.key("return")
            }
        }
    }
    // Physical ANSI keycodes; provisioned guest keyboard layout is ABC.
    func stroke(_ character: Character) throws -> (UInt16, NSEvent.ModifierFlags) {
        let mapping: [Character: UInt16] = ["a": 0, "s": 1, "d": 2, "f": 3, "h": 4, "g": 5, "z": 6, "x": 7, "c": 8, "v": 9, "b": 11, "q": 12, "w": 13, "e": 14, "r": 15, "y": 16, "t": 17, "1": 18, "2": 19, "3": 20, "4": 21, "6": 22, "5": 23, "=": 24, "9": 25, "7": 26, "-": 27, "8": 28, "0": 29, "]": 30, "o": 31, "u": 32, "[": 33, "i": 34, "p": 35, "\r": 36, "l": 37, "j": 38, "'": 39, "k": 40, ";": 41, "\\": 42, ",": 43, "/": 44, "n": 45, "m": 46, ".": 47, "\t": 48, "`": 50]
        if character == " " { return (49, []) }
        if character == "\n" { return (36, []) }
        if let code = mapping[character] { return (code, []) }
        let shifted: [Character: Character] = ["!": "1", "@": "2", "#": "3", "$": "4", "%": "5", "^": "6", "&": "7", "*": "8", "(": "9", ")": "0", "_": "-", "+": "=", "{": "[", "}": "]", "|": "\\", ":": ";", "\"": "'", "<": ",", ">": ".", "?": "/", "~": "`"]
        if let base = shifted[character], let code = mapping[base] { return (code, .shift) }
        let lower = String(character).lowercased()
        if String(character) != lower, lower.count == 1, let code = mapping[Character(lower)] { return (code, .shift) }
        throw InputError.invalid
    }
    func key(_ specification: String) throws {
        var parts = specification.lowercased().split(separator: "+").map(String.init)
        guard let key = parts.popLast() else { throw InputError.invalid }
        var flags: NSEvent.ModifierFlags = []
        for part in parts {
            switch part {
            case "cmd": flags.insert(.command)
            case "shift": flags.insert(.shift)
            case "ctrl": flags.insert(.control)
            case "alt", "option": flags.insert(.option)
            default: throw InputError.invalid
            }
        }
        // F2, F5, F7 and F8 with Control move keyboard focus (menu bar, toolbar, all controls, status menus), in any
        // language and layout.
        let named: [String: UInt16] = ["return":36, "tab":48, "space":49, "delete":51, "escape":53,
                                      "left":123, "right":124, "down":125, "up":126,
                                      "f2":120, "f5":96, "f7":98, "f8":100]
        if let code = named[key] { try send(code: code, flags: flags) }
        else if key.count == 1 {
            let stroke = try stroke(Character(key))
            try send(code: stroke.0, flags: flags.union(stroke.1))
        } else { throw InputError.invalid }
    }
    /// Keys go to the VM's own keyboard, never through the view. The view only passes typing on from a key window, and
    /// one that believes it is in a key window also taps the Mac's keyboard system-wide: everything the person at the
    /// Mac types, in whatever app, would go into the VM.
    func send(code: UInt16, flags: NSEvent.ModifierFlags) throws {
        guard let vm, vm.state == .running else { throw InputError.invalid }
        let keyboard = try GuestKeyboard(vm)
        let modifiers: [(NSEvent.ModifierFlags, UInt16)] = [(.control, 59), (.option, 58), (.shift, 56), (.command, 55)]
        let held = modifiers.filter { flags.contains($0.0) }.map(\.1)
        try keyboard.send(held.map { ($0, true) } + [(code, true), (code, false)] + held.reversed().map { ($0, false) })
    }

    /// Click at a fraction (x, y; origin top-left) of the whole VM window, as `screen` reports it.
    func click(x: Double, y: Double) throws {
        guard let view, let window = view.window, vm?.state == .running, (0...1).contains(x), (0...1).contains(y) else { throw InputError.invalid }
        let point = NSPoint(x: x * window.frame.width, y: (1 - y) * window.frame.height)
        func mouse(_ type: NSEvent.EventType) -> NSEvent {
            NSEvent.mouseEvent(with: type, location: point, modifierFlags: [],
                               timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                               context: nil, eventNumber: 0, clickCount: 1, pressure: type == .leftMouseUp ? 0 : 1)!
        }
        view.mouseMoved(with: mouse(.mouseMoved))
        Thread.sleep(forTimeInterval: 0.1)
        view.mouseDown(with: mouse(.leftMouseDown))
        Thread.sleep(forTimeInterval: 0.08)
        view.mouseUp(with: mouse(.leftMouseUp))
    }

    func respond(_ connection: NWConnection, _ reply: [String: Any]) {
        let out = (try? JSONSerialization.data(withJSONObject: reply)) ?? Data()
        connection.send(content: out + Data([10]), completion: .contentProcessed { _ in connection.cancel() })
    }
    struct Word { let text: String; let box: CGRect }  // box: fractions of the window, origin top-left

    /// Vision text recognition, one entry per word. `.accurate` costs ~0.1 s a frame but keeps
    /// adjacent menu titles apart and reads small grey labels that `.fast` merges or drops.
    nonisolated static func recognize(_ image: CGImage) throws -> [(line: String, words: [Word])] {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.recognitionLanguages = ["en-US"]
        try VNImageRequestHandler(cgImage: image).perform([request])
        return (request.results ?? []).compactMap { observation in
            guard let candidate = observation.topCandidates(1).first else { return nil }
            let line = candidate.string
            var words: [Word] = []
            line.enumerateSubstrings(in: line.startIndex..., options: .byWords) { word, range, _, _ in
                guard let word, let r = try? candidate.boundingBox(for: range)?.boundingBox else { return }
                words.append(Word(text: word, box: CGRect(x: r.minX, y: 1 - r.maxY, width: r.width, height: r.height)))
            }
            return (line, words)
        }
    }

    /// Find `text` (one or more words, case-insensitive) on screen and click its centre.
    @MainActor func clickText(_ text: String, menuBarOnly: Bool) async throws -> [String: Any] {
        guard let number = view?.window?.windowNumber else { throw InputError.invalid }
        let image = try await capture(number)
        let words = try await Task.detached(priority: .userInitiated) { try Self.recognize(image) }.value
            .flatMap { $0.words }.filter { !menuBarOnly || $0.box.midY < 0.08 }
        let wanted = text.lowercased().split(separator: " ").map(String.init)
        guard !wanted.isEmpty else { throw InputError.invalid }
        for start in words.indices where start + wanted.count <= words.count {
            let run = Array(words[start..<start + wanted.count])
            guard zip(run, wanted).allSatisfy({ $0.text.lowercased() == $1 }) else { continue }
            let box = run.dropFirst().reduce(run[0].box) { $0.union($1.box) }
            try click(x: box.midX, y: box.midY)
            return ["ok": true, "x": box.midX, "y": box.midY]
        }
        return ["ok": false, "error": "text not on screen: \(text)"]
    }

    /// This VM window only, at 2x, via ScreenCaptureKit.
    @MainActor func capture(_ number: Int) async throws -> CGImage {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        guard let window = content.windows.first(where: { $0.windowID == CGWindowID(number) && $0.owningApplication?.processID == getpid() })
        else { throw InputError.invalid }
        // Capture at the display's real scale: asking a 1x display for 2x draws the window into the
        // top-left quarter, which throws off every position. Then upscale 1x frames for OCR.
        let scale = view?.window?.backingScaleFactor ?? 2
        let settings = SCStreamConfiguration()
        settings.width = Int(window.frame.width * scale)
        settings.height = Int(window.frame.height * scale)
        settings.showsCursor = false
        let image = try await SCScreenshotManager.captureImage(contentFilter: SCContentFilter(desktopIndependentWindow: window), configuration: settings)
        guard scale < 2 else { return image }
        let width = Int(window.frame.width * 2), height = Int(window.frame.height * 2)
        guard let context = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                                      space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else { return image }
        context.interpolationQuality = .high
        context.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
        return context.makeImage() ?? image
    }

    @MainActor func screen(recognize: Bool) async throws -> [String: Any] {
        guard let number = view?.window?.windowNumber else { throw InputError.invalid }
        let cg = try await capture(number)
        let path = file.deletingLastPathComponent().appendingPathComponent("screen.png")
        guard let png = NSBitmapImageRep(cgImage: cg).representation(using: .png, properties: [:]) else { throw InputError.invalid }
        try png.write(to: path, options: .atomic)
        if !recognize { return ["ok": true, "path": path.path] }
        let lines = try await Task.detached(priority: .userInitiated) { try Self.recognize(cg) }.value
        return ["ok": true, "path": path.path, "text": lines.map { $0.line }.joined(separator: "\n"),
                "items": lines.flatMap { $0.words }.map { ["text": $0.text, "x": $0.box.midX, "y": $0.box.midY,
                                                         "w": $0.box.width, "h": $0.box.height] }]
    }

    /// The window for a person to use the VM (signing in to an Apple Account in System Settings, say), or out of
    /// sight again. The appliance runs as an accessory app with its window off screen: shown, it becomes a regular
    /// app (Dock icon, keyboard) and the idle suspend waits; hidden, it goes back, and the idle clock starts over.
    @MainActor func setShown(_ show: Bool) {
        guard let window = view?.window else { return }
        machine.attended = show
        view?.capturesSystemKeys = show
        if show {
            if hiddenPolicy == nil { hiddenPolicy = NSApp.activationPolicy() }
            NSApp.setActivationPolicy(.regular)
            if let window = window as? VMWindow, window.tucked { window.bringOut() }
            else if !window.isVisible { window.center() }
            window.makeKeyAndOrderFront(nil)
            window.makeFirstResponder(view)
            NSApp.activate(ignoringOtherApps: true)
        } else {
            // Ordered out first either way: that gives up key status, and with it the view's tap on the keyboard.
            window.orderOut(nil)
            if let window = window as? VMWindow, window.automated { window.tuckAway() }
            if let policy = hiddenPolicy { NSApp.setActivationPolicy(policy); hiddenPolicy = nil }
            frontDoor?.touch()
        }
    }
    private var hiddenPolicy: NSApplication.ActivationPolicy?

    func receive(_ connection: NWConnection, data: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 8192) { [weak self] chunk, _, complete, error in
            guard let self else { connection.cancel(); return }
            var data = data
            if let chunk { data.append(chunk) }
            guard data.count <= 8192, error == nil else { connection.cancel(); return }
            if !data.contains(10) {
                if complete { connection.cancel() } else { self.receive(connection, data: data) }
                return
            }
            var reply: [String: Any] = ["ok": false]
            do {
                guard let request = try JSONSerialization.jsonObject(with: data) as? [String: String],
                      request["token"] == self.token else { throw NSError(domain: "control", code: 1) }
                switch request["operation"] {
                case "status": break
                case "screen", "capture":
                    Task { @MainActor in
                        do {
                            let result = try await self.screen(recognize: request["operation"] == "screen")
                            self.respond(connection, result)
                        } catch {
                            self.respond(connection, ["ok": false, "error": "Own-window capture failed; allow Screen Recording for the runner if requested."])
                        }
                    }
                    return
                case "key":
                    guard let key = request["key"] else { throw InputError.invalid }
                    try self.key(key)
                case "click-text":
                    guard let text = request["text"] else { throw InputError.invalid }
                    Task { @MainActor in
                        let reply = (try? await self.clickText(text, menuBarOnly: request["region"] == "menubar"))
                            ?? ["ok": false, "error": "Own-window capture failed; allow Screen Recording for the runner if requested."]
                        self.respond(connection, reply)
                    }
                    return
                case "click":
                    guard let x = request["x"].flatMap(Double.init), let y = request["y"].flatMap(Double.init) else { throw InputError.invalid }
                    try self.click(x: x, y: y)
                case "type":
                    guard let text = request["text"], text.utf8.count <= 2048 else { throw InputError.invalid }
                    // Validate the whole string before sending any events.
                    let strokes = try text.map { try self.stroke($0) }
                    for stroke in strokes { try self.send(code: stroke.0, flags: stroke.1); Thread.sleep(forTimeInterval: 0.01) }
                case "show", "hide":
                    let show = request["operation"] == "show"
                    Task { @MainActor in
                        do {
                            if show { try await self.machine.running() }
                            self.setShown(show)
                            self.respond(connection, self.state())
                        } catch { self.respond(connection, ["ok": false, "error": "show failed: \(error.localizedDescription)"]) }
                    }
                    return
                case "network-on": MainActor.assumeIsolated { self.vm?.networkDevices.first?.attachment = self.machine.attachment }
                case "network-off": self.vm?.networkDevices.first?.attachment = nil
                case "shutdown":
                    if let vm = self.vm, vm.state == .stopped { DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { exit(0) } }
                    else if self.vm == nil {
                        // Suspended: a clean shutdown needs the guest, so resume it and then ask.
                        Task { @MainActor in try? await self.machine.running(); self.askForShutdown() }
                    } else { self.askForShutdown() }
                case "force-stop":
                    // Suspended, its saved state stays valid: the next run resumes it.
                    guard let vm = self.vm, vm.state != .stopped else { DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { exit(0) }; break }
                    vm.stop { error in
                        if let error { print("STOP ERROR: \(error)") } else { exit(0) }
                    }
                case "clock":
                    Task { @MainActor in
                        guard let vm = self.vm else { self.respond(connection, ["ok": false, "error": "suspended"]); return }
                        let reply = await self.machine.setGuestClock(vm)
                        self.respond(connection, ["ok": reply == "ok", "reply": reply])
                    }
                    return
                case "quit":
                    // Saved (when it can be) and exited: the next start resumes it. Answered once saved.
                    Task { @MainActor in
                        await self.machine.quit("control") {
                            self.respond(connection, ["ok": true, "phase": self.machine.phase.rawValue])
                            DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { exit(0) }
                        }
                    }
                    return
                case "update":
                    // A release's programs for the guest, with its signed manifest (core/src/vm_update.rs), which the app wrote into the
                    // bundle as guest-update: carried to guest-bridge on vsock 6972, which checks and installs it, and
                    // answered with the guest's reply line. The guest checks the signature; this only carries it.
                    let package = self.dir.appendingPathComponent("guest-update")
                    Task { @MainActor in
                        do {
                            let channel = try await self.machine.connect(port: 6972)
                            self.frontDoor?.touch()
                            let fd = channel.fileDescriptor
                            let reply = await Task.detached { () -> String in
                                guard let data = try? Data(contentsOf: package) else { return "error the runner couldn't read the package" }
                                var timeout = timeval(tv_sec: 120, tv_usec: 0)
                                setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
                                setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
                                var sent = 0
                                while sent < data.count {
                                    let n = data.withUnsafeBytes { write(fd, $0.baseAddress! + sent, data.count - sent) }
                                    if n < 0 && errno == EINTR { continue }
                                    // The guest stops reading at the first thing it refuses: its reply says why.
                                    if n <= 0 { break }
                                    sent += n
                                }
                                shutdown(fd, SHUT_WR)
                                var reply = [UInt8](), buffer = [UInt8](repeating: 0, count: 4096)
                                while reply.count < 65536 {
                                    let n = read(fd, &buffer, buffer.count)
                                    if n < 0 && errno == EINTR { continue }
                                    if n <= 0 { break }
                                    reply.append(contentsOf: buffer[0..<n])
                                }
                                return String(decoding: reply, as: UTF8.self)
                            }.value
                            channel.close()
                            self.frontDoor?.touch()
                            if reply.hasPrefix("ok") { self.respond(connection, ["ok": true, "reply": reply]) }
                            else { self.respond(connection, ["ok": false, "error": reply.isEmpty ? "the guest closed the connection without answering"
                                : "the VM refused the update: " + reply.trimmingCharacters(in: .whitespacesAndNewlines).replacingOccurrences(of: "error ", with: "", options: .anchored)]) }
                        } catch { self.respond(connection, ["ok": false, "error": "couldn't reach the guest's update port: \(error.localizedDescription)"]) }
                    }
                    return
                case "suspend", "resume":
                    let suspend = request["operation"] == "suspend"
                    Task { @MainActor in
                        do {
                            if suspend { try await self.machine.suspend() } else { try await self.machine.running() }
                            self.respond(connection, self.state())
                        } catch { self.respond(connection, ["ok": false, "error": "\(request["operation"]!) failed: \(error.localizedDescription)"]) }
                    }
                    return
                default: throw NSError(domain: "control", code: 2)
                }
                reply = self.state()
            } catch { reply["error"] = "command failed: \(error.localizedDescription)" }
            self.respond(connection, reply)
        }
    }

    func state() -> [String: Any] {
        var reply: [String: Any] = ["ok": true, "state": vm?.state.rawValue ?? -1, "phase": MainActor.assumeIsolated { machine.phase.rawValue },
                                    "network": vm?.networkDevices.first?.attachment != nil, "running": vm?.state == .running,
                                    "recovery": recovery, "shown": MainActor.assumeIsolated { machine.attended },
                                    "visible": MainActor.assumeIsolated { view?.window?.isVisible ?? false }]
        if let frontDoor { reply["anisette"] = "http://127.0.0.1:\(frontDoor.port)" }
        return reply
    }
}

/// `serve`: the appliance. Network on, the anisette front door on host loopback, suspended when idle and resumed by the
/// next request. A VM that is woken again soon after it was suspended would have been better left running, so each such
/// wake doubles the idle period (up to an hour), and a sleep of more than an hour puts it back.
@MainActor func serve(_ machine: Machine, control: ControlServer, settings: VMSettings) throws -> AnyObject {
    let door = try FrontDoor(port: settings.frontDoorPort)
    control.frontDoor = door
    let base = settings.idleSeconds
    var idlePeriod = base
    machine.onRunning = { slept in
        door.touch()
        guard let slept, base > 0 else { return }
        if slept < idlePeriod { idlePeriod = min(idlePeriod * 2, max(base, 3600)) } else if slept > 3600 { idlePeriod = base }
        print("idle period now \(Int(idlePeriod)) s")
    }
    door.start(machine)
    print("ANISETTE \(door.port) (http://127.0.0.1:\(door.port)), suspend after \(Int(base)) s idle")
    if base > 0 && machine.unsaveable == nil {
        Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { _ in
            MainActor.assumeIsolated {
                guard machine.phase == .running, !machine.attended, let idle = door.idle(), idle >= idlePeriod else { return }
                Task { do { try await machine.suspend() } catch { print("SUSPEND FAILED: \(error.localizedDescription)") } }
            }
        }
    }
    // A sleeping Mac freezes the guest with its clock: suspend it instead, and the next request after the wake resumes it.
    return NSWorkspace.shared.notificationCenter.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { _ in
        Task { @MainActor in await machine.hostWillSleep() }
    } as AnyObject
}

/// Stopping without pulling the plug: SIGTERM (launchd tearing the session down, or `kill`), SIGINT (Ctrl-C) and the
/// start of a logout or shutdown (which the quit event follows) all save the VM before the runner exits.
@MainActor func saveOnStop(_ machine: Machine) -> [AnyObject] {
    var keep: [AnyObject] = []
    for number in [SIGTERM, SIGINT] {
        signal(number, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
        source.setEventHandler { Task { @MainActor in await machine.quit(number == SIGTERM ? "SIGTERM" : "SIGINT") } }
        source.resume()
        keep.append(source)
    }
    keep.append(NSWorkspace.shared.notificationCenter.addObserver(forName: NSWorkspace.willPowerOffNotification, object: nil, queue: .main) { _ in
        Task { @MainActor in await machine.quit("logout or shutdown") }
    } as AnyObject)
    // Without these, macOS may kill an idle-looking app at logout instead of asking it to quit.
    ProcessInfo.processInfo.disableSuddenTermination()
    ProcessInfo.processInfo.disableAutomaticTermination("a virtual machine runs")
    return keep
}

/// `_VZKeyboard` and `_VZKeyEvent`, Virtualization.framework's private way to press a VM's keys with no view and no
/// window. There is no public one that leaves the Mac's keyboard alone.
private struct GuestKeyboard {
    private let keyboard: NSObject
    private let eventClass: AnyClass
    private static let initializer = NSSelectorFromString("initWithType:keyCode:")
    private static let sender = NSSelectorFromString("sendKeyEvents:")

    init(_ vm: VZVirtualMachine) throws {
        let list = NSSelectorFromString("_keyboards")
        guard vm.responds(to: list),
              let keyboard = (vm.perform(list)?.takeUnretainedValue() as? [NSObject])?.first,
              keyboard.responds(to: Self.sender),
              let eventClass = NSClassFromString("_VZKeyEvent"),
              class_respondsToSelector(eventClass, Self.initializer) else { throw ControlServer.InputError.noKeyboard }
        (self.keyboard, self.eventClass) = (keyboard, eventClass)
    }

    func send(_ strokes: [(code: UInt16, down: Bool)]) throws {
        typealias Init = @convention(c) (AnyObject, Selector, Int, UInt16) -> Unmanaged<AnyObject>?
        let make = unsafeBitCast(class_getMethodImplementation(eventClass, Self.initializer)!, to: Init.self)
        let events = try strokes.map { stroke -> AnyObject in
            let blank = (eventClass as AnyObject).perform(NSSelectorFromString("alloc")).takeUnretainedValue()
            guard let event = make(blank, Self.initializer, stroke.down ? 0 : 1, stroke.code) else { throw ControlServer.InputError.noKeyboard }
            return event.takeRetainedValue()
        }
        keyboard.perform(Self.sender, with: events as NSArray)
    }
}

/// The runner's window.
final class VMWindow: NSWindow {
    /// An automated run's, which waits tucked away whenever nobody has asked to see it.
    private(set) var automated = false
    private(set) var tucked = false
    /// A tucked window must never be the key one: whoever is at the Mac would be typing into it.
    override var canBecomeKey: Bool { !tucked && super.canBecomeKey }

    /// Below the desktop, under the wallpaper. It has to stay on screen, since recoveryOS is read by capturing it, and
    /// `orderBack` alone doesn't keep it back: the first window an app that isn't active yet orders in lands in front
    /// of everyone's, and takes the focus along.
    func tuckAway() {
        (automated, tucked) = (true, true)
        level = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.desktopWindow)) - 1)
        collectionBehavior = [.canJoinAllSpaces, .stationary, .ignoresCycle]
        orderBack(nil)
    }

    func bringOut() {
        tucked = false
        level = .normal
        collectionBehavior = []
        center()
    }
}

/// `background`: an automated run. It is an accessory app (no Dock icon, never active) whose window nobody sees, so a
/// setup that takes minutes does not cover or steal the keyboard from whoever is at the Mac.
///
/// `shares` (ci profile only) mounts a job's two directories. `ephemeral` marks a job's throwaway clone: it always cold boots,
/// never saves its state when stopped (SIGTERM just ends it) and is deleted by whoever cloned it.
@MainActor func run(dir: URL, network: Bool, recovery: Bool, background: Bool = false, serving: Bool = false,
                    shares: JobShares? = nil, ephemeral: Bool = false) throws {
    let profile = Profile.of(Bundle_(dir: dir))
    if profile.isolated && (network || recovery || serving) {
        fail("a \(profile.name) bundle has no network device: it can't run with --network=on, setup or serve")
    }
    let lock = open(dir.appendingPathComponent(".lock").path, O_RDWR | O_CREAT, 0o600)
    guard lock >= 0, flock(lock, LOCK_EX | LOCK_NB) == 0 else { fail("bundle is already in use") }
    defer { close(lock) }
    let saved = !ephemeral && FileManager.default.fileExists(atPath: Machine.savedState(dir).path)
    if recovery && saved { fail("this VM is suspended; resume and shut it down first (apparition vm shutdown does both)") }
    // recoveryOS runs from a RAM disk and shows a black screen forever in 2 GiB (and in 1.5), so recovery gets the same
    // 4 GiB as the install; the appliance itself only needs its small size.
    let config = try configuration(dir, network: network, minimumMemoryMB: recovery ? 4096 : 0, shares: shares)
    // A configuration VZ can't save (a device without save support) still runs; it just never suspends.
    var unsaveable: String?
    do { try config.validateSaveRestoreSupport() } catch { unsaveable = error.localizedDescription }
    let delegate = Delegate()
    let status = GuestStatus(directory: dir.appendingPathComponent("guest-status"))
    let statusListener = VZVirtioSocketListener()
    statusListener.delegate = status
    let machine = Machine(dir: dir, configuration: config, network: network, delegate: delegate, statusListener: statusListener)
    if let unsaveable, !recovery { print("SUSPEND UNAVAILABLE: \(unsaveable)") }
    // recoveryOS runs from a RAM disk and is never resumed: it just stops.
    machine.unsaveable = recovery ? "recoveryOS" : ephemeral ? "ephemeral job VM" : unsaveable
    let control = try ControlServer(machine: machine, dir: dir, recovery: recovery)
    control.guestStatus = status
    control.powerButtonShutdown = profile.isolated
    let observers = saveOnStop(machine) + (serving ? [try serve(machine, control: control, settings: VMSettings.load(Bundle_(dir: dir)))] : [])

    let app = NSApplication.shared
    app.setActivationPolicy(background ? .accessory : .regular)
    app.delegate = delegate
    let view = VZVirtualMachineView()
    machine.view = view
    control.view = view
    // Taps the Mac's keyboard for the VM (Cmd+Tab and the like), so only for a window someone is using.
    view.capturesSystemKeys = !background
    // A fixed display (APPARITION_VM_DISPLAY) keeps its size; otherwise the guest display follows the window.
    view.automaticallyReconfiguresDisplay = ProcessInfo.processInfo.environment["APPARITION_VM_DISPLAY"] == nil
    let win = VMWindow(contentRect: NSRect(x: 0, y: 0, width: 1280, height: 800),
                       styleMask: [.titled, .closable, .resizable, .miniaturizable],
                       backing: .buffered, defer: false)
    win.title = recovery ? "Apparition — Recovery" : "Apparition macOS 26"
    win.contentView = view
    win.makeFirstResponder(view)
    // Serving, closing a window someone showed hides it again; the appliance carries on (quitting stays `vm quit`).
    let closer = serving || profile.isolated ? WindowCloser { MainActor.assumeIsolated { control.setShown(false) } } : nil
    win.delegate = closer
    if background && (serving || profile.isolated) { delegate.quitWhenWindowCloses = false }
    if background && (serving || profile.isolated) {
        // The appliance and a CI job have nothing to show: the window stays off screen, with no Dock icon. `vm control
        // BUNDLE show` brings it up to troubleshoot a run, and closing it hides it again.
    } else if background {
        win.tuckAway()
    } else {
        win.makeKeyAndOrderFront(nil)
        app.activate(ignoringOtherApps: true)
    }
    if recovery || !saved { try machine.boot(recovery: recovery) }
    else {
        print("resuming the saved state")
        Task {
            guard !(await machine.restore()) else { return }
            do { try machine.boot(recovery: false) } catch { fail("boot failed: \(error)") }
        }
    }
    withExtendedLifetime((control, status, statusListener, machine, observers, closer)) { app.run() }
}

// MARK: main

umask(0o077)
setvbuf(stdout, nil, _IOLBF, 0)
signal(SIGPIPE, SIG_IGN)  // a client that hangs up mid-reply must not take the runner with it
let args = CommandLine.arguments
let usage = "usage: vm create <ipsw> <new-bundle> [diskGB] | install <ipsw> <bundle> | run <bundle> --network=off|on [--share-in=DIR --share-out=DIR] [--ephemeral] [--background] | serve <bundle> [--background] | setup <bundle> [--background] | control <bundle> status|show|hide|shutdown|force-stop|quit|suspend|resume [--wait SECONDS]"
guard args.count >= 3 else { fail(usage) }
switch args[1] {
case "create", "install":
    guard args.count >= 4, args.count <= (args[1] == "create" ? 5 : 4) else { fail(usage) }
    let gb: Int
    if args.count == 5 { guard let value = Int(args[4]) else { fail("invalid diskGB") }; gb = value }
    else { gb = 64 }
    Task {
        do {
            let ipsw = URL(fileURLWithPath: args[2])
            let dir = URL(fileURLWithPath: args[3])
            if args[1] == "create" { try await create(ipsw: ipsw, dir: dir, diskGB: gb) }
            else { try await install(ipsw: ipsw, dir: dir) }
            exit(0)
        } catch { fail("\(args[1]) failed: \(error)") }
    }
    RunLoop.main.run()
case "control":
    // vm control BUNDLE status|show|hide|shutdown|force-stop|quit|suspend|resume [--wait SECONDS]: the runner's control endpoint
    // (control.json in the bundle) from a shell, for any bundle. With --wait, exits 0 once the runner has gone.
    let controlUsage = "usage: vm control BUNDLE status|show|hide|shutdown|force-stop|quit|suspend|resume [--wait SECONDS]"
    guard args.count == 4 || args.count == 6, ["status", "show", "hide", "shutdown", "force-stop", "quit", "suspend", "resume"].contains(args[3]) else { fail(controlUsage) }
    var wait = 0
    if args.count == 6 { guard args[4] == "--wait", let seconds = Int(args[5]), seconds > 0 else { fail(controlUsage) }; wait = seconds }
    let endpoint = URL(fileURLWithPath: args[2]).appendingPathComponent("control.json")
    guard let raw = try? Data(contentsOf: endpoint), let info = try? JSONSerialization.jsonObject(with: raw) as? [String: Any],
          let port = info["port"] as? Int, let token = info["token"] as? String else { fail("no running VM here (\(endpoint.path) is missing)") }
    func send(_ operation: String) -> String? {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { return nil }
        defer { close(fd) }
        var timeout = timeval(tv_sec: 190, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = in_port_t(UInt16(port)).bigEndian
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        let connected = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
        }
        guard connected == 0,
              var line = try? JSONSerialization.data(withJSONObject: ["token": token, "operation": operation]) else { return nil }
        line.append(10)
        _ = line.withUnsafeBytes { write(fd, $0.baseAddress, line.count) }
        var reply = Data(), buffer = [UInt8](repeating: 0, count: 4096)
        while true {
            let count = read(fd, &buffer, buffer.count)
            if count <= 0 { break }
            reply.append(contentsOf: buffer.prefix(count))
            if reply.contains(10) { break }
        }
        return String(data: reply, encoding: .utf8) ?? ""
    }
    guard let reply = send(args[3]) else { fail("the VM's runner is not running (its control endpoint refused the connection)") }
    print(reply.trimmingCharacters(in: .whitespacesAndNewlines))
    if wait > 0 {
        // The runner exits when the guest has powered off; its endpoint then refuses connections.
        let deadline = Date().addingTimeInterval(Double(wait))
        while Date() < deadline {
            if send("status") == nil { print("stopped"); exit(0) }
            sleep(2)
        }
        fail("still running after \(wait) s")
    }
    exit(0)
case "run", "setup", "serve":
    let recovery = args[1] == "setup", serving = args[1] == "serve"
    let background = args.last == "--background"
    let rest = Array(args.dropFirst(2).dropLast(background ? 1 : 0))  // bundle [--network=…] [--share-in=…] [--share-out=…] [--ephemeral]
    var network = false, ephemeral = false, sawNetworkFlag = false
    var shareIn: String?, shareOut: String?
    for option in rest.dropFirst() {
        guard !(recovery || serving) else { fail(usage) }
        switch option {
        case "--network=off": network = false; sawNetworkFlag = true
        case "--network=on": network = true; sawNetworkFlag = true
        case "--ephemeral": ephemeral = true
        default:
            if option.hasPrefix("--share-in=") { shareIn = String(option.dropFirst("--share-in=".count)) }
            else if option.hasPrefix("--share-out=") { shareOut = String(option.dropFirst("--share-out=".count)) }
            else { fail(usage) }
        }
    }
    guard !rest.isEmpty, recovery || serving || sawNetworkFlag, (shareIn == nil) == (shareOut == nil) else { fail(usage) }
    var shares: JobShares?
    if let shareIn, let shareOut {
        for path in [shareIn, shareOut] {
            var isDirectory: ObjCBool = false
            guard FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory), isDirectory.boolValue else { fail("\(path) is not a directory") }
        }
        shares = JobShares(input: URL(fileURLWithPath: shareIn).resolvingSymlinksInPath(),
                           output: URL(fileURLWithPath: shareOut).resolvingSymlinksInPath())
    }
    // Recovery needs NAT to fetch the setup script, and the appliance to reach Apple. Setup Assistant must use network=off.
    try MainActor.assumeIsolated {
        try run(dir: URL(fileURLWithPath: rest[0]), network: recovery || serving || network, recovery: recovery,
                background: background, serving: serving, shares: shares, ephemeral: ephemeral)
    }
default: fail(usage)
}
