import Foundation

/// The game's data folder (VICTORY_DATA_DIR): one `<title id>/{saves, storage, temp}` per title. Where the field
/// is empty the game keeps it in the Wine prefix (`%LOCALAPPDATA%\victory\data`), which a new prefix has empty: a
/// run from the launcher then starts the game from its beginning (the owner's first run from 0.3.0 did, 22
/// December 2026). So the launcher shows the folder a run would use and how many saves it holds, and warns where
/// there are none.
public enum DataFolder {
    /// The save files in `base`, of all its titles together; nil when no title there has a saves folder (or the
    /// folder is not there at all). Files are counted, at any depth: the game makes `saves/<user id>/` at its
    /// first start, before anything is saved, so the folders alone say nothing.
    public static func saves(in base: String) -> Int? {
        let fm = FileManager.default
        let titles = (try? fm.contentsOfDirectory(atPath: base))?.filter { !$0.hasPrefix(".") } ?? []
        var found = false
        var n = 0
        for title in titles {
            let saves = ((base as NSString).appendingPathComponent(title) as NSString).appendingPathComponent("saves")
            var isDir: ObjCBool = false
            guard fm.fileExists(atPath: saves, isDirectory: &isDir), isDir.boolValue else { continue }
            found = true
            for case let rel as String in fm.enumerator(atPath: saves) ?? FileManager.DirectoryEnumerator() {
                if (rel as NSString).lastPathComponent.hasPrefix(".") { continue }
                var d: ObjCBool = false
                if fm.fileExists(atPath: (saves as NSString).appendingPathComponent(rel), isDirectory: &d), !d.boolValue { n += 1 }
            }
        }
        return found ? n : nil
    }
}
