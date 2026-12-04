// Native pasteboard and window probes for paste-image-gui.py on macOS.
import AppKit
import CoreGraphics
import ImageIO

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("paste-preview-macos: \(message)\n".utf8))
    exit(1)
}

/// The fixture may only alter a disposable hosted runner's desktop state.
func requireHostedRunner() {
    let environment = ProcessInfo.processInfo.environment
    guard environment["GITHUB_ACTIONS"] == "true",
          environment["RUNNER_ENVIRONMENT"] == "github-hosted"
    else {
        fail("the native desktop test requires an isolated GitHub-hosted runner")
    }
}

func fixtureClipboard() -> NSPasteboard {
    requireHostedRunner()
    return NSPasteboard.general
}

/// Publish a pure PNG or a mixed PNG/text clipboard without format conversion.
func seedClipboard(_ path: URL, text: String? = nil) throws {
    let png = try Data(contentsOf: path)
    let clipboard = fixtureClipboard()
    let item = NSPasteboardItem()
    guard item.setData(png, forType: .png) else {
        fail("could not publish the PNG to the test runner's pasteboard")
    }
    if let text, !item.setString(text, forType: .string) {
        fail("could not publish mixed clipboard text to the test runner's pasteboard")
    }
    clipboard.clearContents()
    guard clipboard.writeObjects([item]) else {
        fail("could not replace the test runner's pasteboard")
    }
}

/// Identify the fixture window even if the spawned WezTerm is in the background.
func findWindow(pid: pid_t) {
    let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                            kCGNullWindowID) as? [[String: Any]] ?? []
    let ids = windows.compactMap { window -> UInt32? in
        guard window[kCGWindowOwnerPID as String] as? pid_t == pid,
              window[kCGWindowLayer as String] as? Int == 0
        else { return nil }
        return window[kCGWindowNumber as String] as? UInt32
    }
    guard ids.count <= 1 else { fail("WezTerm process \(pid) exposed multiple normal windows: \(ids)") }
    if let id = ids.first { print(id) }
}

/// Match the fixture's left-red/right-blue regions in color-managed window pixels.
func hasPreview(_ path: URL) -> Bool {
    guard let source = CGImageSourceCreateWithURL(path as CFURL, nil),
          let image = CGImageSourceCreateImageAtIndex(source, 0, nil),
          let srgb = CGColorSpace(name: CGColorSpace.sRGB)
    else { fail("could not decode screenshot at \(path.path)") }

    let stride = image.width * 4
    var pixels = [UInt8](repeating: 0, count: stride * image.height)
    return pixels.withUnsafeMutableBytes { bytes in
        let bitmap = CGBitmapInfo.byteOrder32Big.rawValue | CGImageAlphaInfo.premultipliedLast.rawValue
        guard let context = CGContext(data: bytes.baseAddress, width: image.width,
                                      height: image.height, bitsPerComponent: 8,
                                      bytesPerRow: stride, space: srgb, bitmapInfo: bitmap)
        else { fail("could not convert screenshot to RGBA") }
        context.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))

        var consecutive = 0
        for row in 0..<image.height {
            var reds = 0
            var blues = 0
            var lastRed = -1
            var firstBlue = image.width
            for column in 0..<image.width {
                let offset = row * stride + column * 4
                let (red, green, blue) = (bytes[offset], bytes[offset + 1], bytes[offset + 2])
                // Allow for color conversion and the GUI's native pixel density.
                if red >= 200 && green <= 70 && blue <= 70 {
                    reds += 1
                    lastRed = column
                }
                if blue >= 200 && green <= 70 && red <= 70 {
                    blues += 1
                    firstBlue = min(firstBlue, column)
                }
            }
            consecutive = reds >= 32 && blues >= 32 && lastRed < firstBlue ? consecutive + 1 : 0
            if consecutive >= 20 { return true }
        }
        return false
    }
}

let arguments = CommandLine.arguments
guard arguments.count >= 2,
      arguments.count == (arguments[1] == "clipboard-mixed" ? 4 : 3)
else {
    fail("usage: paste-preview-macos clipboard <png> | clipboard-text <text> | " +
         "clipboard-mixed <png> <text> | window <pid> | activate <pid> | preview <png>")
}
let argument = arguments[2]
switch arguments[1] {
case "clipboard":
    do { try seedClipboard(URL(fileURLWithPath: argument)) }
    catch { fail("\(error.localizedDescription)") }
case "clipboard-mixed":
    do { try seedClipboard(URL(fileURLWithPath: argument), text: arguments[3]) }
    catch { fail("\(error.localizedDescription)") }
case "clipboard-text":
    let clipboard = fixtureClipboard()
    clipboard.clearContents()
    guard clipboard.setString(argument, forType: .string) else {
        fail("could not publish text to the test runner's pasteboard")
    }
case "window":
    guard let pid = pid_t(argument), pid > 0 else { fail("invalid process ID: \(argument)") }
    findWindow(pid: pid)
case "activate":
    requireHostedRunner()
    guard let pid = pid_t(argument), pid > 0,
          let app = NSRunningApplication(processIdentifier: pid),
          app.isActive || app.activate(options: [.activateIgnoringOtherApps])
    else { fail("could not activate the test window for process \(argument)") }
case "preview":
    if hasPreview(URL(fileURLWithPath: argument)) { print("yes") }
default:
    fail("unknown command: \(arguments[1])")
}
