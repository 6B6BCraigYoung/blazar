import Darwin
import Dispatch
import Foundation
import Virtualization

private let memory: UInt64 = 1 << 30
private let outputLimit = 512 * 1024

private func fail(_ message: String, _ status: Int32) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    Darwin._exit(status)
}

private func stagedFile(_ path: String, maximum: Int64) -> URL {
    let components = path.split(separator: "/", omittingEmptySubsequences: false)
    guard components.count > 2, components.first?.isEmpty == true,
          components.dropFirst().allSatisfy({ !$0.isEmpty && $0 != "." && $0 != ".." })
    else { fail("Boot input must be an absolute staged path.", 64) }
    let url = URL(fileURLWithPath: path)
    var parent = stat()
    var file = stat()
    guard lstat(url.deletingLastPathComponent().path, &parent) == 0,
          (parent.st_mode & S_IFMT) == S_IFDIR, parent.st_uid == geteuid(),
          (parent.st_mode & 0o7777) == 0o700,
          lstat(path, &file) == 0, (file.st_mode & S_IFMT) == S_IFREG,
          file.st_uid == geteuid(), [0o400, 0o600].contains(file.st_mode & 0o7777),
          file.st_nlink == 1, file.st_size > 0, file.st_size <= maximum
    else { fail("Boot input must be a private staged file in its owner's private directory.", 65) }
    return url
}

private func nonblocking(_ fd: Int32) {
    let flags = fcntl(fd, F_GETFL)
    guard flags >= 0, fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 else {
        fail("Cannot monitor the VM pipes.", 74)
    }
}

// The parent owns the write end for the lifetime of the job. This pipe is
// never attached to the guest. An unexpected byte also revokes the job.
private func checkOwner() {
    var byte: UInt8 = 0
    while true {
        let count = read(STDIN_FILENO, &byte, 1)
        if count < 0 && errno == EINTR { continue }
        if count < 0 && (errno == EAGAIN || errno == EWOULDBLOCK) { return }
        Darwin._exit(125)
    }
}

private func ownerMonitor() -> DispatchSourceRead {
    var info = stat()
    guard fstat(STDIN_FILENO, &info) == 0, (info.st_mode & S_IFMT) == S_IFIFO else {
        fail("VM stdin must be an owner pipe.", 64)
    }
    nonblocking(STDIN_FILENO)
    checkOwner()
    let monitor = DispatchSource.makeReadSource(fileDescriptor: STDIN_FILENO,
                                                queue: .global(qos: .userInitiated))
    monitor.setEventHandler(handler: checkOwner)
    monitor.resume()
    return monitor
}

private final class Guest: NSObject, VZVirtualMachineDelegate {
    // VM callbacks, serial reads and finalization all run on the main queue.
    private var machine: VZVirtualMachine?
    private let console = Pipe()
    private let monitor: DispatchSourceRead
    private var result = Data()
    private var stopped = false
    private var serialClosed = false

    init(kernel: URL, initramfs: URL) throws {
        let loader = VZLinuxBootLoader(kernelURL: kernel)
        loader.initialRamdiskURL = initramfs
        loader.commandLine = "console=hvc0 quiet loglevel=0 rdinit=/init panic=-1"

        let config = VZVirtualMachineConfiguration()
        config.platform = VZGenericPlatformConfiguration()
        config.bootLoader = loader
        config.cpuCount = 2
        config.memorySize = memory
        config.storageDevices = []
        config.networkDevices = []
        config.directorySharingDevices = []
        config.socketDevices = []
        config.memoryBalloonDevices = []
        config.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
        let serial = VZVirtioConsoleDeviceSerialPortConfiguration()
        serial.attachment = VZFileHandleSerialPortAttachment(fileHandleForReading: nil,
                                                             fileHandleForWriting: console.fileHandleForWriting)
        config.serialPorts = [serial]
        try config.validate()
        machine = VZVirtualMachine(configuration: config, queue: .main)
        let fd = console.fileHandleForReading.fileDescriptor
        nonblocking(fd)
        monitor = DispatchSource.makeReadSource(fileDescriptor: fd, queue: .main)
        super.init()
    }

    func start() {
        monitor.setEventHandler { [weak self] in self?.drain() }
        monitor.resume()
        machine?.delegate = self
        machine?.start { result in
            if case .failure = result { fail("Linux test VM could not start.", 69) }
        }
    }

    func guestDidStop(_ virtualMachine: VZVirtualMachine) {
        stopped = true
        machine?.delegate = nil
        machine = nil
        try? console.fileHandleForWriting.close()
        drain()
        // The Virtualization service may still hold a writer during this
        // callback. Let the final data/EOF arrive, never return a partial frame.
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak self] in
            self?.drain()
            fail("Linux test VM serial output did not close.", 74)
        }
    }

    func virtualMachine(_ virtualMachine: VZVirtualMachine, didStopWithError error: Error) {
        fail("Linux test VM stopped with an error.", 70)
    }

    private func drain() {
        var chunk = [UInt8](repeating: 0, count: 16 * 1024)
        while !serialClosed {
            let count = chunk.withUnsafeMutableBytes { raw in
                read(console.fileHandleForReading.fileDescriptor, raw.baseAddress, raw.count)
            }
            if count < 0 {
                if errno == EINTR { continue }
                if errno == EAGAIN || errno == EWOULDBLOCK { return }
                fail("Cannot read Linux test VM serial output.", 74)
            }
            if count == 0 {
                serialClosed = true
                monitor.cancel()
                break
            }
            guard count <= outputLimit - result.count else { fail("Linux test VM exceeded its output limit.", 74) }
            result.append(contentsOf: chunk.prefix(count))
        }
        if stopped && serialClosed {
            do {
                try FileHandle.standardOutput.write(contentsOf: result)
            } catch {
                fail("Cannot return Linux test VM output.", 74)
            }
            Darwin._exit(0)
        }
    }
}

@main
private enum TestVM {
    static func main() {
        let args = Array(CommandLine.arguments.dropFirst())
        if args == ["--self-check"] {
            guard VZVirtualMachine.isSupported else { fail("Virtualization unavailable.", 69) }
            print("Virtualization supported")
            return
        }
        guard args.count == 4, args[0] == "--kernel", args[2] == "--initramfs" else {
            fail("Usage: blazar-test-vm --kernel /path --initramfs /path", 64)
        }

        // Independent of the VZ callback queue and of the parent draining stdout.
        signal(SIGALRM) { _ in Darwin._exit(124) }
        var signals = sigset_t()
        sigemptyset(&signals)
        sigaddset(&signals, SIGALRM)
        pthread_sigmask(SIG_UNBLOCK, &signals, nil)
        alarm(115)

        let owner = ownerMonitor()
        let kernel = stagedFile(args[1], maximum: 256 << 20)
        let initramfs = stagedFile(args[3], maximum: 768 << 20)
        guard VZVirtualMachine.isSupported else { fail("Virtualization unavailable.", 69) }
        do {
            let guest = try Guest(kernel: kernel, initramfs: initramfs)
            withExtendedLifetime((guest, owner)) {
                guest.start()
                dispatchMain()
            }
        } catch {
            fail("Linux test VM configuration is unsupported.", 69)
        }
    }
}
