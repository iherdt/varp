// mark.swift OUT.png: Varp's mark for the menu bar, as a template picture (black, the back of the ribbon lighter), 44 x 34 pixels for 22 x 17 points
import AppKit
let w = 44, h = 34, pad: CGFloat = 2
let space = CGColorSpaceCreateDeviceRGB()
let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0, space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
// The mark's own numbers (brand/varp-mark.svg): x 212...808, y 292...732, y down.
let scale = min((CGFloat(w) - 2 * pad) / 596, (CGFloat(h) - 2 * pad) / 440)
let dx = (CGFloat(w) - 596 * scale) / 2, dy = (CGFloat(h) - 440 * scale) / 2
func p(_ x: CGFloat, _ y: CGFloat) -> CGPoint { CGPoint(x: dx + (x - 212) * scale, y: CGFloat(h) - dy - (y - 292) * scale) }
func polygon(_ points: [(CGFloat, CGFloat)], alpha: CGFloat) {
    ctx.setFillColor(CGColor(red: 0, green: 0, blue: 0, alpha: alpha)); ctx.setStrokeColor(CGColor(red: 0, green: 0, blue: 0, alpha: alpha))
    ctx.setLineWidth(16 * scale); ctx.setLineJoin(.round)
    ctx.beginPath(); ctx.addLines(between: points.map { p($0.0, $0.1) }); ctx.closePath(); ctx.drawPath(using: .fillStroke)
}
ctx.setBlendMode(.copy)
polygon([(596, 292), (736, 292), (544, 614.4), (474, 497)], alpha: 0.55)
polygon([(212, 292), (352, 292), (544, 614.4), (474, 732)], alpha: 1)
let a = p(612, 732), b = p(808, 632)
ctx.setFillColor(CGColor(red: 0, green: 0, blue: 0, alpha: 1))
ctx.addPath(CGPath(roundedRect: CGRect(x: a.x, y: a.y, width: b.x - a.x, height: b.y - a.y), cornerWidth: 20 * scale, cornerHeight: 20 * scale, transform: nil)); ctx.fillPath()
let rep = NSBitmapImageRep(cgImage: ctx.makeImage()!)
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
