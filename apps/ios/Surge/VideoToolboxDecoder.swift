import AVFoundation
import CoreMedia
import Foundation
import VideoToolbox

/// Hardware VideoToolbox Annex-B (H.264 / HEVC) low-latency decoder rendering
/// directly into an `AVSampleBufferDisplayLayer`.
final class VideoToolboxDecoder {
    let displayLayer = AVSampleBufferDisplayLayer()
    private let isHevc: Bool
    private var formatDesc: CMVideoFormatDescription?
    private var session: VTDecompressionSession?
    private var sps: Data?
    private var pps: Data?
    private var vps: Data?
    private let lock = NSLock()

    init(codec: String) {
        self.isHevc = (codec == "h265" || codec == "hevc")
        displayLayer.videoGravity = .resizeAspect
    }

    deinit {
        if let s = session {
            VTDecompressionSessionInvalidate(s)
        }
    }

    func decodeAnnexB(_ packet: Data, ptsUs: UInt64, isConfig: Bool) {
        lock.lock()
        defer { lock.unlock() }

        let nalus = Self.splitAnnexB(packet)
        var avccSlices = Data()

        for nalu in nalus where !nalu.isEmpty {
            if isHevc {
                let type = (nalu[0] >> 1) & 0x3F
                switch type {
                case 32: vps = nalu
                case 33: sps = nalu
                case 34: pps = nalu
                default:
                    Self.appendLengthPrefixed(nalu, into: &avccSlices)
                }
            } else {
                let type = nalu[0] & 0x1F
                switch type {
                case 7: sps = nalu
                case 8: pps = nalu
                case 6: break // SEI
                default:
                    Self.appendLengthPrefixed(nalu, into: &avccSlices)
                }
            }
        }

        if isConfig || formatDesc == nil {
            rebuildFormatIfReady()
        }
        guard !avccSlices.isEmpty, let fmt = formatDesc, let sess = session else { return }

        var block: CMBlockBuffer?
        let len = avccSlices.count
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: len,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: len,
            flags: 0,
            blockBufferOut: &block
        ) == noErr, let block else { return }

        avccSlices.withUnsafeBytes { raw in
            if let base = raw.baseAddress {
                _ = CMBlockBufferReplaceDataBytes(
                    with: base,
                    blockBuffer: block,
                    offsetIntoDestination: 0,
                    dataLength: len
                )
            }
        }

        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: CMTime(value: CMTimeValue(ptsUs), timescale: 1_000_000),
            decodeTimeStamp: .invalid
        )
        var sampleSize = len
        var sampleBuf: CMSampleBuffer?
        guard CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: block,
            formatDescription: fmt,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sampleBuf
        ) == noErr, let sampleBuf else { return }

        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuf, createIfNecessary: true) {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }

        var flagsOut = VTDecodeInfoFlags()
        VTDecompressionSessionDecodeFrame(
            sess,
            sampleBuffer: sampleBuf,
            flags: [._EnableAsynchronousDecompression, ._1xRealTimePlayback],
            infoFlagsOut: &flagsOut
        ) { [weak self] status, _, imageBuffer, pts, _ in
            guard status == noErr, let pixelBuf = imageBuffer, let self else { return }
            self.enqueuePixelBuffer(pixelBuf, pts: pts)
        }
    }

    private func rebuildFormatIfReady() {
        var desc: CMFormatDescription?
        if isHevc {
            guard let v = vps, let s = sps, let p = pps else { return }
            v.withUnsafeBytes { vp in
                s.withUnsafeBytes { sp in
                    p.withUnsafeBytes { pp in
                        let ptrs = [
                            vp.bindMemory(to: UInt8.self).baseAddress!,
                            sp.bindMemory(to: UInt8.self).baseAddress!,
                            pp.bindMemory(to: UInt8.self).baseAddress!,
                        ]
                        let sizes = [v.count, s.count, p.count]
                        _ = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                            allocator: kCFAllocatorDefault,
                            parameterSetCount: 3,
                            parameterSetPointers: ptrs,
                            parameterSetSizes: sizes,
                            nalUnitHeaderLength: 4,
                            extensions: nil,
                            formatDescriptionOut: &desc
                        )
                    }
                }
            }
        } else {
            guard let s = sps, let p = pps else { return }
            s.withUnsafeBytes { sp in
                p.withUnsafeBytes { pp in
                    let ptrs = [
                        sp.bindMemory(to: UInt8.self).baseAddress!,
                        pp.bindMemory(to: UInt8.self).baseAddress!,
                    ]
                    let sizes = [s.count, p.count]
                    _ = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        allocator: kCFAllocatorDefault,
                        parameterSetCount: 2,
                        parameterSetPointers: ptrs,
                        parameterSetSizes: sizes,
                        nalUnitHeaderLength: 4,
                        formatDescriptionOut: &desc
                    )
                }
            }
        }
        guard let desc else { return }
        if let old = session {
            VTDecompressionSessionInvalidate(old)
            session = nil
        }
        formatDesc = desc
        let attrs: [CFString: Any] = [
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
        ]
        var sess: VTDecompressionSession?
        VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            formatDescription: desc,
            decoderSpecification: nil,
            imageBufferAttributes: attrs as CFDictionary,
            outputCallback: nil,
            decompressionSessionOut: &sess
        )
        session = sess
    }

    private func enqueuePixelBuffer(_ pixelBuf: CVImageBuffer, pts: CMTime) {
        var fmt: CMVideoFormatDescription?
        guard CMVideoFormatDescriptionCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuf,
            formatDescriptionOut: &fmt
        ) == noErr, let fmt else { return }

        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: pts, decodeTimeStamp: .invalid)
        var out: CMSampleBuffer?
        guard CMSampleBufferCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuf,
            dataReady: true,
            makeDataReadyCallback: nil,
            refcon: nil,
            formatDescription: fmt,
            sampleTiming: &timing,
            sampleBufferOut: &out
        ) == noErr, let out else { return }

        DispatchQueue.main.async { [displayLayer] in
            if displayLayer.status == .failed { displayLayer.flush() }
            displayLayer.enqueue(out)
        }
    }

    private static func appendLengthPrefixed(_ nalu: Data, into out: inout Data) {
        var lenBE = UInt32(nalu.count).bigEndian
        withUnsafeBytes(of: &lenBE) { out.append(contentsOf: $0) }
        out.append(nalu)
    }

    static func splitAnnexB(_ data: Data) -> [Data] {
        let bytes = [UInt8](data)
        var starts: [(nalStart: Int, codeStart: Int)] = []
        var i = 0
        while i + 3 <= bytes.count {
            if bytes[i] == 0 && bytes[i + 1] == 0 {
                if bytes[i + 2] == 1 {
                    starts.append((i + 3, i))
                    i += 3
                    continue
                } else if i + 4 <= bytes.count && bytes[i + 2] == 0 && bytes[i + 3] == 1 {
                    starts.append((i + 4, i))
                    i += 4
                    continue
                }
            }
            i += 1
        }
        guard !starts.isEmpty else { return [data] }
        return starts.enumerated().map { idx, pos in
            let end = (idx + 1 < starts.count) ? starts[idx + 1].codeStart : bytes.count
            return Data(bytes[pos.nalStart..<end])
        }
    }
}
