import AppKit
import CoreGraphics

let args = Array(CommandLine.arguments.dropFirst())
var i = 0
var target: pid_t?
func post(_ event: CGEvent?) {
    if let target {
        event?.postToPid(target)
    } else {
        event?.post(tap: .cghidEventTap)
    }
}
while i < args.count {
    let operation = args[i]
    i += 1
    switch operation {
    case "windows":
        let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)! as! [[String: Any]]
        for window in windows where (window[kCGWindowOwnerName as String] as? String)?.lowercased() == "zed" && window[kCGWindowLayer as String] as? Int == 0 {
            print(window[kCGWindowNumber as String]!, window[kCGWindowOwnerPID as String]!, window[kCGWindowName as String] ?? "", window[kCGWindowBounds as String]!)
        }
    case "raise":
        let pid = pid_t(args[i])!; i += 1
        target = pid
        let app = AXUIElementCreateApplication(pid)
        var value: CFTypeRef?
        if AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &value) == .success,
           let win = (value as? [AXUIElement])?.first {
            print("raise", AXUIElementPerformAction(win, kAXRaiseAction as CFString).rawValue)
        }
        Thread.sleep(forTimeInterval: 0.3)
    case "click":
        let p = CGPoint(x: Double(args[i])!, y: Double(args[i+1])!); i += 2
        for type: CGEventType in [.mouseMoved, .leftMouseDown, .leftMouseUp] {
            post(CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: p, mouseButton: .left))
            Thread.sleep(forTimeInterval: 0.04)
        }
        Thread.sleep(forTimeInterval: 0.25)
    case "key":
        let code = CGKeyCode(args[i])!; let mask = UInt64(args[i+1])!; i += 2
        for down in [true, false] {
            let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down)!
            event.flags = CGEventFlags(rawValue: mask)
            post(event)
        }
        Thread.sleep(forTimeInterval: 0.25)
    case "text":
        let text = Array(args[i].utf16); i += 1
        for down in [true, false] {
            let event = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down)!
            text.withUnsafeBufferPointer { event.keyboardSetUnicodeString(stringLength: $0.count, unicodeString: $0.baseAddress!) }
            post(event)
        }
        Thread.sleep(forTimeInterval: 0.25)
    default:
        fatalError("Unknown operation: \(operation)")
    }
}
