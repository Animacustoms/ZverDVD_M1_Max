import Darwin
import Foundation

/// The copy of the data folder a benchmark runs on. The scenario changes the world and the game then saves by
/// itself, so it never runs on the player's own folder: that one is only read here. The copy is made in the
/// launcher's folder, holds the mark without which the game refuses the scenario, and is removed afterwards.
public enum BenchmarkCopy {
    /// The file that says "a copy made for a scenario run" (rush.rs, COPY_MARK).
    public static let mark = ".victory-rush-copy"
    static let prefix = "copy-"

    /// Where the copies are made: ~/Library/Application Support/ZverDVD/benchmark.
    public static var root: String { Settings.fileURL.deletingLastPathComponent().appendingPathComponent("benchmark").path }

    public enum Problem: Error, Equatable {
        case noFolder
        /// A link inside the folder: what is behind it would be the player's own file, not a copy.
        case link(String)
        /// The folder chosen lies in the launcher's own, or the other way round.
        case overlaps
        case failed(String)
    }

    /// What a copy would take, looked at before anything is made.
    public struct Plan: Equatable, Sendable {
        /// The files, by their paths in the folder.
        public var files: [String] = []
        public var bytes: Int64 = 0
        /// APFS clones: made at once, and taking no room. Else every byte is copied.
        public var clones = false
        /// The room on the launcher's volume.
        public var free: Int64 = 0
        /// What must be free: the copy, and 2 GiB for what the game writes meanwhile.
        public var needed: Int64 { (clones ? 0 : bytes) + 2 << 30 }
        public var fits: Bool { free >= needed }

        public init(files: [String] = [], bytes: Int64 = 0, clones: Bool = false, free: Int64 = 0) {
            (self.files, self.bytes, self.clones, self.free) = (files, bytes, clones, free)
        }
    }

    /// What of a title's folder is copied: what the game reads. Not its crash reports, nor copies kept by hand.
    static func wanted(_ name: String) -> Bool {
        let n = name.lowercased()
        return !(n.hasSuffix(".dmp") || n.hasSuffix("crash.log") || n.hasSuffix("crashes.log") || n.contains(".bak") || n == ".ds_store")
    }

    public static func plan(source: String, root: String = root) throws -> Plan {
        let base = (source as NSString).resolvingSymlinksInPath
        guard kind(base) == S_IFDIR else { throw Problem.noFolder }
        let own = resolved(root)
        guard base != own, !base.hasPrefix(own + "/"), !own.hasPrefix(base + "/") else { throw Problem.overlaps }
        var plan = Plan()
        for title in try names(base) where !title.hasPrefix(".") && wanted(title) {
            let folder = base + "/" + title
            let k = kind(folder)
            if k == S_IFLNK { throw Problem.link(title) }
            guard k == S_IFDIR else { continue }
            for part in ["saves", "storage", "temp"] { try add(title + "/" + part, in: base, to: &plan) }
        }
        let near = existingParent(own)
        plan.clones = clones(from: base, to: near)
        plan.free = (try? URL(fileURLWithPath: near).resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey]))?
            .volumeAvailableCapacityForImportantUsage ?? 0
        return plan
    }

    /// Makes the copy and gives its path. Files keep their times: the game is told each save's by them.
    public static func make(source: String, root: String = root, plan: Plan, name: String = stamp()) throws -> String {
        let base = (source as NSString).resolvingSymlinksInPath
        let fm = FileManager.default
        do {
            try fm.createDirectory(atPath: root, withIntermediateDirectories: true)
            let copy = resolved(root) + "/" + prefix + name
            // (Not "with intermediate directories": a folder of that name already there is an error.)
            try fm.createDirectory(atPath: copy, withIntermediateDirectories: false)
            // The mark first: a copy left half made is then known for ours, and removed.
            try Data().write(to: URL(fileURLWithPath: copy + "/" + mark))
            for file in plan.files {
                let to = copy + "/" + file
                try fm.createDirectory(atPath: (to as NSString).deletingLastPathComponent, withIntermediateDirectories: true)
                let from = base + "/" + file
                if clonefile(from, to, UInt32(CLONE_NOFOLLOW | CLONE_NOOWNERCOPY)) != 0,
                   copyfile(from, to, nil, copyfile_flags_t(COPYFILE_DATA | COPYFILE_STAT | COPYFILE_NOFOLLOW | COPYFILE_EXCL)) != 0 {
                    let why = String(cString: strerror(errno))
                    _ = remove(copy, root: root)
                    throw Problem.failed(why)
                }
                // A folder kept read-only gives a copy the game can write all the same.
                chflags(to, 0)
                chmod(to, 0o644)
            }
            return copy
        } catch let p as Problem {
            throw p
        } catch {
            throw Problem.failed(error.localizedDescription)
        }
    }

    /// Whether a path is a copy made here, so that it may be removed: only a real folder (no link) directly in the
    /// launcher's own, by its full path as it is, of a copy's name and with the mark in it. It only looks.
    public static func isOurs(_ path: String, root: String = root) -> Bool {
        let own = resolved(root)
        let name = (path as NSString).lastPathComponent
        return own.count > 1 && path == own + "/" + name && name.hasPrefix(prefix) && kind(path) == S_IFDIR
            && kind(path + "/" + mark) == S_IFREG
    }

    /// Removes a copy, and nothing else ([`isOurs`]): anything else is left alone, and `false` said.
    @discardableResult
    public static func remove(_ path: String, root: String = root) -> Bool {
        guard isOurs(path, root: root) else { return false }
        return (try? FileManager.default.removeItem(atPath: path)) != nil
    }

    /// The copies an earlier run left (the launcher was closed meanwhile). To be removed only while no game runs.
    public static func leftovers(root: String = root) -> [String] {
        ((try? names(root)) ?? []).map { resolved(root) + "/" + $0 }.filter { isOurs($0, root: root) }
    }

    /// When the newest game save in the folder was written; nil where there is none. A game save is told by its
    /// size alone (nothing in it is read): the player's settings and progress are saves too, of a few KiB, and are
    /// there before the first real one.
    public static func newestSave(in base: String) -> Date? {
        var newest: Date?
        let root = (base as NSString).resolvingSymlinksInPath
        for title in (try? names(root)) ?? [] where !title.hasPrefix(".") && wanted(title) {
            let saves = URL(fileURLWithPath: root + "/" + title + "/saves")
            let keys: [URLResourceKey] = [.isRegularFileKey, .fileSizeKey, .contentModificationDateKey]
            for case let f as URL in FileManager.default.enumerator(at: saves, includingPropertiesForKeys: keys) ?? .init() {
                guard let v = try? f.resourceValues(forKeys: Set(keys)), v.isRegularFile == true, (v.fileSize ?? 0) >= 64 << 10,
                      let d = v.contentModificationDate else { continue }
                newest = max(newest ?? d, d)
            }
        }
        return newest
    }

    public static func stamp(_ now: Date = Date()) -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyyMMdd-HHmmss"
        return f.string(from: now)
    }

    // MARK: Files

    private static func add(_ rel: String, in base: String, to plan: inout Plan) throws {
        let path = base + "/" + rel
        var st = stat()
        guard lstat(path, &st) == 0 else { return }
        switch st.st_mode & S_IFMT {
        case S_IFLNK: throw Problem.link(rel)
        case S_IFDIR:
            for name in try names(path) where wanted(name) { try add(rel + "/" + name, in: base, to: &plan) }
        case S_IFREG:
            plan.files.append(rel)
            plan.bytes += Int64(st.st_size)
        default: break
        }
    }

    private static func names(_ path: String) throws -> [String] {
        do { return try FileManager.default.contentsOfDirectory(atPath: path).sorted() } catch { throw Problem.failed(error.localizedDescription) }
    }

    /// What is at the path itself, a link not followed (0: nothing).
    private static func kind(_ path: String) -> mode_t {
        var st = stat()
        return lstat(path, &st) == 0 ? st.st_mode & S_IFMT : 0
    }

    private static func resolved(_ path: String) -> String { (path as NSString).resolvingSymlinksInPath }

    private static func existingParent(_ path: String) -> String {
        var p = path
        while p != "/", kind(p) == 0 { p = (p as NSString).deletingLastPathComponent }
        return p
    }

    private static func clones(from: String, to: String) -> Bool {
        let keys: Set<URLResourceKey> = [.volumeIdentifierKey, .volumeSupportsFileCloningKey]
        guard let a = try? URL(fileURLWithPath: from).resourceValues(forKeys: keys),
              let b = try? URL(fileURLWithPath: to).resourceValues(forKeys: keys),
              let x = a.volumeIdentifier, let y = b.volumeIdentifier else { return false }
        return x.isEqual(y) && a.volumeSupportsFileCloning == true
    }
}
