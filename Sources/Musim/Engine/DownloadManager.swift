import Foundation
import AppKit
import UserNotifications

/// Download queue + history — the heart of Musim. Runs yt-dlp processes with
/// bounded concurrency, parses live progress, persists history to JSON.
@MainActor
final class DownloadManager: ObservableObject {
    static let shared = DownloadManager()

    @Published var items: [DownloadItem] = []
    private var processes: [String: Process] = [:]
    /// Items already retried once after an automatic engine refresh — stops loops.
    private var autoHealed: Set<String> = []
    /// Items parked while the engine refreshes after a stale-engine failure —
    /// the scheduler must not restart them on the old binary in the meantime.
    private var awaitingEngine: Set<String> = []
    private let settings = AppSettings.shared
    private let historyURL: URL

    var active: [DownloadItem] { items.filter { [.pending, .downloading, .processing].contains($0.status) } }
    var history: [DownloadItem] { items.filter { [.completed, .error, .cancelled].contains($0.status) } }

    /// Completed downloads, newest first — kept visible on the download page
    /// (faded). The page shows up to 50; older ones live on in Activity history.
    var recentlyFinished: [DownloadItem] {
        items.filter { $0.status == .completed }
            .sorted { ($0.completedAt ?? .distantPast) > ($1.completedAt ?? .distantPast) }
    }

    private init() {
        historyURL = YtDlpManager.shared.supportDir.appendingPathComponent("history.json")
        load()
        // anything left mid-download from a previous run is stale
        for i in items.indices where [.pending, .downloading, .processing].contains(items[i].status) {
            items[i].status = .cancelled
        }
    }

    // MARK: Queue API

    /// Enqueue fully-configured items from the pre-download options sheet.
    func enqueue(prepared: [DownloadItem]) {
        SoundFX.shared.play(.save)
        for var item in prepared {
            item.status = .pending
            item.platform = Platform.detect(from: item.url)
            items.insert(item, at: 0)
        }
        pump()
    }

    func enqueue(urls: [String], type: MediaType? = nil) {
        SoundFX.shared.play(.save)
        for url in urls {
            var item = DownloadItem(url: url, title: url, type: type ?? settings.oneClickType)
            item.platform = Platform.detect(from: url)
            item.quality = settings.oneClickQuality
            item.container = settings.container
            items.insert(item, at: 0)
            fetchInfo(for: item.id)
        }
        pump()
    }

    func cancel(_ id: String) {
        awaitingEngine.remove(id)
        processes[id]?.terminate()
        processes[id] = nil
        update(id) { $0.status = .cancelled }
        pump()
    }

    func retry(_ id: String) {
        autoHealed.remove(id)
        update(id) {
            $0.status = .pending
            $0.progress = DownloadProgressInfo()
            $0.errorMessage = nil
        }
        pump()
    }

    func remove(_ id: String) {
        awaitingEngine.remove(id)
        processes[id]?.terminate()
        items.removeAll { $0.id == id }
        save()
    }

    func clearHistory() {
        items.removeAll { [.completed, .error, .cancelled].contains($0.status) }
        save()
    }

    // MARK: Info fetch (title/thumbnail/metadata before download)

    private func fetchInfo(for id: String) {
        guard let bin = YtDlpManager.shared.binaryPath,
              let item = items.first(where: { $0.id == id }) else { return }
        let args = ArgsBuilder.infoArgs(url: item.url, settings: settings)
        Task { @MainActor in
            let out = await Task.detached { Self.run(bin: bin, args: args) }.value
            guard let data = out.data(using: .utf8),
                  let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return }
            DownloadManager.shared.update(id) { it in
                it.title = json["title"] as? String ?? it.title
                it.thumbnailURL = json["thumbnail"] as? String
                it.duration = json["duration"] as? Double
                it.uploader = json["uploader"] as? String
                it.channel = json["channel"] as? String ?? json["uploader"] as? String
                it.descriptionText = json["description"] as? String
                it.viewCount = json["view_count"] as? Int
                it.formatNote = (json["resolution"] as? String) ?? (json["format_note"] as? String)
                it.ext = json["ext"] as? String
                it.audioFormat = json["acodec"] as? String
            }
        }
    }

    nonisolated private static func run(bin: String, args: [String]) -> String {
        String(decoding: runCapture(bin: bin, args: args).out, as: UTF8.self)
    }

    // MARK: Scheduler

    private func pump() {
        let running = items.filter { $0.status == .downloading || $0.status == .processing }.count
        var slots = settings.maxConcurrentDownloads - running
        guard slots > 0 else { save(); return }
        for item in items.reversed() where item.status == .pending && !awaitingEngine.contains(item.id) {
            guard slots > 0 else { break }
            start(item)
            slots -= 1
        }
        save()
    }

    private func start(_ item: DownloadItem) {
        guard let bin = YtDlpManager.shared.binaryPath else {
            update(item.id) { $0.status = .error; $0.errorMessage = settings.language == .malay ? "Enjin yt-dlp belum dipasang" : "yt-dlp is not installed yet" }
            return
        }
        settings.ensureDownloadDirectory()
        update(item.id) { $0.status = .downloading }
        if settings.notifyOnComplete {
                notify(title: item.type == .video ? (settings.language == .malay ? "Sedang menyimpan video" : "Saving video")
                                              : (settings.language == .malay ? "Sedang menyimpan audio" : "Saving audio"),
                   body: item.title)
        }

        let args = ArgsBuilder.build(item: item, settings: settings, ffmpeg: YtDlpManager.shared.ffmpegPath)
        MediaProber.debug("DL start args=\(args.joined(separator: " "))")
        let p = Process()
        p.executableURL = URL(fileURLWithPath: bin)
        p.arguments = args
        p.environment = engineEnvironment()
        let out = Pipe(), err = Pipe()
        p.standardOutput = out
        p.standardError = err
        let id = item.id

        // Output arrives in arbitrary chunks: buffer bytes and only hand over
        // whole lines, so a progress line or the saved-file path is never cut
        // in half and a UTF-8 character split across chunks isn't dropped.
        // Delivered via the main queue (FIFO) so lines stay in order, and the
        // download is only finished once both pipes hit EOF *and* the process
        // exited — otherwise the last lines (the saved path, the ERROR) could
        // arrive after the item was already marked done or failed.
        let group = DispatchGroup()
        group.enter(); group.enter(); group.enter()
        let outLines = LineBuffer(), errLines = LineBuffer()
        out.fileHandleForReading.readabilityHandler = { handle in
            let data = handle.availableData
            let lines = data.isEmpty ? outLines.finish() : outLines.feed(data)
            if !lines.isEmpty {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { DownloadManager.shared.handleLines(id: id, lines: lines) }
                }
            }
            if data.isEmpty, outLines.markClosed() { handle.readabilityHandler = nil; group.leave() }
        }
        err.fileHandleForReading.readabilityHandler = { handle in
            let data = handle.availableData
            let lines = data.isEmpty ? errLines.finish() : errLines.feed(data)
            if !lines.isEmpty {
                let text = lines.joined(separator: "\n") + "\n"
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { DownloadManager.shared.update(id) { $0.log += text } }
                }
            }
            if data.isEmpty, errLines.markClosed() { handle.readabilityHandler = nil; group.leave() }
        }
        let exitCode = LockedValue<Int32>(0)
        p.terminationHandler = { proc in
            exitCode.set(proc.terminationStatus)
            group.leave()
        }
        processes[id] = p
        do { try p.run() } catch {
            out.fileHandleForReading.readabilityHandler = nil
            err.fileHandleForReading.readabilityHandler = nil
            update(id) { $0.status = .error; $0.errorMessage = error.localizedDescription }
            processes[id] = nil
            return
        }
        group.notify(queue: .main) {
            MainActor.assumeIsolated { DownloadManager.shared.finished(id: id, code: exitCode.get()) }
        }
    }

    private func handleLines(id: String, lines: [String]) {
        for line in lines {
            if line.hasPrefix("MUSIM|") {
                let parts = line.split(separator: "|", omittingEmptySubsequences: false).map(String.init)
                if parts.count >= 6 {
                    let percent = Double(parts[1].replacingOccurrences(of: "%", with: "").trimmingCharacters(in: .whitespaces)) ?? 0
                    update(id) {
                        if $0.status == .processing { $0.status = .downloading }
                        $0.progress.percent = percent
                        $0.progress.speed = parts[2].trimmingCharacters(in: .whitespaces)
                        $0.progress.eta = parts[3].trimmingCharacters(in: .whitespaces)
                        $0.progress.downloaded = parts[4].trimmingCharacters(in: .whitespaces)
                        $0.progress.total = parts[5].trimmingCharacters(in: .whitespaces)
                    }
                }
            } else if line.hasPrefix("MUSIMFILE|") {
                let path = String(line.dropFirst("MUSIMFILE|".count))
                update(id) { $0.savedFilePath = path }
            } else if line.contains("[Merger]") || line.contains("[ExtractAudio]") || line.contains("[EmbedThumbnail]") {
                update(id) {
                    // A late line from a cancelled run must not revive it.
                    if $0.status == .downloading { $0.status = .processing }
                    $0.log += line + "\n"
                }
            } else {
                update(id) { $0.log += line + "\n" }
            }
        }
    }

    private func finished(id: String, code: Int32) {
        processes[id] = nil
        guard let item = items.first(where: { $0.id == id }) else { return }
        MediaProber.debug("DL finished code=\(code) status=\(item.status.rawValue) logtail=\(String(item.log.suffix(500)))")
        if item.status == .cancelled { pump(); return }
        if code == 0 {
            update(id) {
                $0.status = .completed
                $0.progress.percent = 100
                $0.completedAt = Date()
                if let path = $0.savedFilePath,
                   let size = try? FileManager.default.attributesOfItem(atPath: path)[.size] as? Int64 {
                    $0.fileSize = size
                }
            }
            LibraryStore.shared.refresh()
            SoundFX.shared.play(.complete)
            if let done = items.first(where: { $0.id == id }) { ReportLogger.shared.log(done) }
            if settings.notifyOnComplete {
                notify(title: item.type == .video ? (settings.language == .malay ? "Video disimpan" : "Video saved")
                                                  : (settings.language == .malay ? "Audio disimpan" : "Music saved"),
                       body: item.title)
            }
        } else {
            // A stale download engine returns HTTP 403 / "format not available"
            // once a site rotates its streaming. Refresh yt-dlp and retry once
            // before surfacing the failure to the user.
            let logLower = item.log.lowercased()
            let looksStale = logLower.contains("http error 403")
                || logLower.contains("forbidden")
                || logLower.contains("unable to download video data")
                || logLower.contains("nsig extraction failed")
                || logLower.contains("sign in to confirm")
                || logLower.contains("failed to extract any player response")
                || logLower.contains("requested format is not available")
            if looksStale && !autoHealed.contains(id) {
                autoHealed.insert(id)
                awaitingEngine.insert(id)
                update(id) {
                    $0.status = .pending
                    $0.errorMessage = nil
                    $0.progress = DownloadProgressInfo()
                    $0.log += settings.language == .malay
                        ? "\n[Musim] Mengemas kini enjin yt-dlp, mencuba semula…\n"
                        : "\n[Musim] Updating yt-dlp engine, retrying…\n"
                }
                Task {
                    await YtDlpManager.shared.refreshEngineNow()
                    self.awaitingEngine.remove(id)
                    self.pump()
                }
                // Let other queued downloads use the free slot meanwhile.
                pump()
                return
            }
            update(id) {
                $0.status = .error
                // Turn the raw yt-dlp log into a short, human message (removed /
                // private / login-required / network) instead of dumping stderr.
                $0.errorMessage = friendlyError(from: $0.log)
            }
            SoundFX.shared.play(.error)
            if settings.notifyOnComplete {
                notify(title: settings.language == .malay ? "Simpanan gagal" : "Save failed", body: item.title)
            }
        }
        pump()
    }

    private func notify(title: String, body: String) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil))
    }

    /// The download record for a saved file, if Musim downloaded it — used to
    /// index Library search by platform, channel, and original title.
    func record(forPath path: String) -> DownloadItem? {
        items.first { $0.savedFilePath == path }
    }

    // MARK: File actions

    func revealInFinder(_ item: DownloadItem) {
        if let path = item.savedFilePath, FileManager.default.fileExists(atPath: path) {
            NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
        } else {
            NSWorkspace.shared.open(URL(fileURLWithPath: settings.downloadPath))
        }
    }

    func play(_ item: DownloadItem) {
        guard let path = item.savedFilePath, FileManager.default.fileExists(atPath: path) else { return }
        NSWorkspace.shared.open(URL(fileURLWithPath: path))
    }

    // MARK: Persistence

    private func update(_ id: String, _ mutate: (inout DownloadItem) -> Void) {
        guard let idx = items.firstIndex(where: { $0.id == id }) else { return }
        mutate(&items[idx])
    }

    private func save() {
        // keep log sizes bounded in persisted history
        var toSave = items
        for i in toSave.indices { toSave[i].log = String(toSave[i].log.suffix(2000)) }
        if let data = try? JSONEncoder().encode(toSave) {
            try? data.write(to: historyURL)
        }
    }

    private func load() {
        guard let data = try? Data(contentsOf: historyURL),
              let decoded = try? JSONDecoder().decode([DownloadItem].self, from: data) else { return }
        items = decoded
    }
}

/// Splits a byte stream into UTF-8 lines. Fed from one pipe's readability
/// handler (a serial background queue); the lock keeps it safe regardless.
final class LineBuffer: @unchecked Sendable {
    private var buffer = Data()
    private var closed = false
    private let lock = NSLock()

    func feed(_ data: Data) -> [String] {
        lock.lock(); defer { lock.unlock() }
        buffer.append(data)
        var lines: [String] = []
        while let nl = buffer.firstIndex(of: 0x0A) {
            lines.append(Self.decode(buffer[buffer.startIndex..<nl]))
            buffer.removeSubrange(buffer.startIndex...nl)
        }
        return lines
    }

    /// Whatever is left after EOF (a last line without a newline).
    func finish() -> [String] {
        lock.lock(); defer { lock.unlock() }
        guard !buffer.isEmpty else { return [] }
        let rest = Self.decode(buffer[...])
        buffer.removeAll()
        return [rest]
    }

    /// True the first time only — EOF can be reported more than once.
    func markClosed() -> Bool {
        lock.lock(); defer { lock.unlock() }
        if closed { return false }
        closed = true
        return true
    }

    private static func decode(_ bytes: Data) -> String {
        var s = String(decoding: bytes, as: UTF8.self)
        if s.hasSuffix("\r") { s.removeLast() }
        return s
    }
}

/// A value shared between threads behind a lock.
final class LockedValue<T>: @unchecked Sendable {
    private var value: T
    private let lock = NSLock()
    init(_ value: T) { self.value = value }
    func set(_ v: T) { lock.lock(); value = v; lock.unlock() }
    func get() -> T { lock.lock(); defer { lock.unlock() }; return value }
}
