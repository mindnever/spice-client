// Draws the app icon as a 1024×1024 PNG: swift scripts/make-icon.swift OUT.png
import AppKit

let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "AppIcon.png"
let size = 1024
let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size, bitsPerSample: 8,
                           samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                           bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)

// Background tile, inset like the macOS icon grid.
let tile = NSBezierPath(roundedRect: NSRect(x: 100, y: 100, width: 824, height: 824), xRadius: 185, yRadius: 185)
NSGradient(starting: NSColor(calibratedRed: 0.10, green: 0.45, blue: 0.85, alpha: 1),
           ending: NSColor(calibratedRed: 0.05, green: 0.20, blue: 0.50, alpha: 1))!.draw(in: tile, angle: -90)

// Monitor: bezel, screen, stand.
NSColor(white: 0.95, alpha: 1).setFill()
NSBezierPath(roundedRect: NSRect(x: 230, y: 380, width: 564, height: 390), xRadius: 36, yRadius: 36).fill()
NSBezierPath(rect: NSRect(x: 470, y: 290, width: 84, height: 100)).fill()
NSBezierPath(roundedRect: NSRect(x: 360, y: 260, width: 304, height: 44), xRadius: 22, yRadius: 22).fill()
let screen = NSRect(x: 262, y: 412, width: 500, height: 326)
NSGradient(starting: NSColor(calibratedRed: 0.12, green: 0.14, blue: 0.20, alpha: 1),
           ending: NSColor(calibratedRed: 0.20, green: 0.24, blue: 0.34, alpha: 1))!.draw(in: screen, angle: 90)

// A spice star on the screen.
let star = NSBezierPath()
let c = NSPoint(x: screen.midX, y: screen.midY)
for i in 0..<16 {
    let r: CGFloat = i % 2 == 0 ? 120 : 48
    let a = CGFloat(i) * .pi / 8 + .pi / 2
    let p = NSPoint(x: c.x + r * cos(a), y: c.y + r * sin(a))
    if i == 0 { star.move(to: p) } else { star.line(to: p) }
}
star.close()
NSColor(calibratedRed: 1.0, green: 0.62, blue: 0.15, alpha: 1).setFill()
star.fill()

NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
