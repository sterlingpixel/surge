import CoreMedia
import Foundation
import ReplayKit
import SurgeFFI
import VideoToolbox

/// ReplayKit system-wide screen broadcast extension.
///
/// iOS enforces a strict 50 MB memory cap on broadcast extensions, so we:
/// 1. Disable mDNS/beacon discovery and connect directly to the target `ip:port`
///    written by the host app into `group.dev.surge.app`.
/// 2. Use small 4 MiB QUIC windows and hardware `VTCompressionSession` zero-B-frame
///    real-time H.264 encoding directly from ReplayKit's `CVPixelBuffer`.
/// 3. Advertise `controllable: false` (iOS provides no system-wide input injection API).
final class SampleHandler: RPBroadcastSampleHandler {
    private static let appGroup = "group.dev.surge.app"
    private var engineHandle: OpaquePointer?
    private var screenHandle: OpaquePointer?
    private var compression: VTCompressionSession?
    private var configuredSize: (Int32, Int32) = (0, 0)

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        guard let target = UserDefaults(suiteName: Self.appGroup)?.string(forKey: "broadcast_target"),
              !target.isEmpty else {
            finishBroadcastWithError(Self.err("Select a target device in Surge before starting Screen Broadcast."))
            return
        }

        let cfg = """
        {"name":"iPhone Broadcast","port":0,"mdns":false,"beacon":false,"ephemeral_identity":true,"untrusted":"reject"}
        """
        let h = cfg.withCString { c in surge_start(c, nil, nil, nil) }
        guard let h else {
            let msg = surge_last_error().map { String(cString: $0) } ?? "engine start failed"
            finishBroadcastWithError(Self.err(msg))
            return
        }
        engineHandle = h

        let params = """
        {"width":1080,"height":1920,"fps":60,"bitrate_kbps":10000,"codec":"h264","controllable":false}
        """
        let sh = target.withCString { t in
            params.withCString { p in
                surge_screen_start(h, t, p, nil, nil)
            }
        }
        guard let sh else {
            let msg = surge_last_error().map { String(cString: $0) } ?? "viewer rejected screen cast"
            surge_stop(h)
            engineHandle = nil
            finishBroadcastWithError(Self.err(msg))
            return
        }
        screenHandle = sh
    }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with sampleBufferType: RPSampleBufferType) {
        guard sampleBufferType == .video,
              let sh = screenHandle,
              let imageBuf = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }

        let w = Int32(CVPixelBufferGetWidth(imageBuf))
        let h = Int32(CVPixelBufferGetHeight(imageBuf))
        if compression == nil || configuredSize != (w, h) {
            setupEncoder(width: w, height: h)
        }
        guard let enc = compression else { return }

        var frameProps: CFDictionary?
        if surge_screen_take_keyframe_request(sh) == 1 {
            frameProps = [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary
        }

        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        VTCompressionSessionEncodeFrame(
            enc,
            imageBuffer: imageBuf,
            presentationTimeStamp: pts,
            duration: .invalid,
            frameProperties: frameProps,
            sourceFrameRefcon: nil,
            infoFlagsOut: nil
        )
    }

    override func broadcastFinished() {
        if let enc = compression {
            VTCompressionSessionInvalidate(enc)
            compression = nil
        }
        if let sh = screenHandle {
            surge_screen_stop(sh)
            screenHandle = nil
        }
        if let h = engineHandle {
            surge_stop(h)
            engineHandle = nil
        }
    }

    private func setupEncoder(width: Int32, height: Int32) {
        if let old = compression {
            VTCompressionSessionInvalidate(old)
            compression = nil
        }
        configuredSize = (width, height)

        let refcon = Unmanaged.passUnretained(self).toOpaque()
        var enc: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: width,
            height: height,
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: nil,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: vtOutputCallback,
            refcon: refcon,
            compressionSessionOut: &enc
        )
        guard status == noErr, let enc else { return }

        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_High_AutoLevel)
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: 10_000_000))
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: NSNumber(value: 120))
        VTCompressionSessionPrepareToEncodeFrames(enc)
        compression = enc
    }

    fileprivate func pushEncodedSample(_ sampleBuffer: CMSampleBuffer) {
        guard let sh = screenHandle else { return }
        let ptsSec = CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(sampleBuffer))
        let ptsUs = UInt64(max(0, ptsSec * 1_000_000))

        var isKeyframe = true
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false),
           CFArrayGetCount(attachments) > 0 {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFDictionary.self)
            if let notSync = CFDictionaryGetValue(dict, Unmanaged.passUnretained(kCMSampleAttachmentKey_NotSync).toOpaque()) {
                isKeyframe = !CFBooleanGetValue(unsafeBitCast(notSync, to: CFBoolean.self))
            }
        }

        if isKeyframe, let fmt = CMSampleBufferGetFormatDescription(sampleBuffer) {
            var configAnnexB = Data()
            var spsPtr: UnsafePointer<UInt8>?
            var spsLen = 0
            var count = 0
            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, parameterSetIndex: 0, parameterSetPointerOut: &spsPtr, parameterSetSizeOut: &spsLen, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil) == noErr,
               let spsPtr {
                configAnnexB.append(contentsOf: [0, 0, 0, 1])
                configAnnexB.append(spsPtr, count: spsLen)
            }
            var ppsPtr: UnsafePointer<UInt8>?
            var ppsLen = 0
            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, parameterSetIndex: 1, parameterSetPointerOut: &ppsPtr, parameterSetSizeOut: &ppsLen, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil) == noErr,
               let ppsPtr {
                configAnnexB.append(contentsOf: [0, 0, 0, 1])
                configAnnexB.append(ppsPtr, count: ppsLen)
            }
            if !configAnnexB.isEmpty {
                configAnnexB.withUnsafeBytes { raw in
                    if let base = raw.bindMemory(to: UInt8.self).baseAddress {
                        _ = surge_screen_push(sh, base, configAnnexB.count, ptsUs, 0, 1)
                    }
                }
            }
        }

        guard let block = CMSampleBufferGetDataBuffer(sampleBuffer) else { return }
        var totalLen = 0
        var dataPtr: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &totalLen, dataPointerOut: &dataPtr) == noErr,
              let dataPtr, totalLen > 4 else { return }

        var annexB = Data(capacity: totalLen + 16)
        let raw = UnsafeRawPointer(dataPtr).assumingMemoryBound(to: UInt8.self)
        var offset = 0
        while offset + 4 <= totalLen {
            let nalLen = (Int(raw[offset]) << 24) | (Int(raw[offset + 1]) << 16) | (Int(raw[offset + 2]) << 8) | Int(raw[offset + 3])
            offset += 4
            guard nalLen > 0, offset + nalLen <= totalLen else { break }
            annexB.append(contentsOf: [0, 0, 0, 1])
            annexB.append(raw.advanced(by: offset), count: nalLen)
            offset += nalLen
        }

        let rc: Int32 = annexB.withUnsafeBytes { buf in
            guard let base = buf.bindMemory(to: UInt8.self).baseAddress else { return -1 }
            return surge_screen_push(sh, base, annexB.count, ptsUs, isKeyframe ? 1 : 0, 0)
        }
        if rc < 0 {
            finishBroadcastWithError(Self.err("Receiver disconnected."))
        }
    }

    private static func err(_ message: String) -> NSError {
        NSError(domain: "dev.surge.broadcast", code: 1, userInfo: [NSLocalizedDescriptionKey: message])
    }
}

private func vtOutputCallback(
    outputCallbackRefCon: UnsafeMutableRawPointer?,
    sourceFrameRefCon: UnsafeMutableRawPointer?,
    status: OSStatus,
    infoFlags: VTEncodeInfoFlags,
    sampleBuffer: CMSampleBuffer?
) {
    guard status == noErr, let ref = outputCallbackRefCon, let sb = sampleBuffer else { return }
    let handler = Unmanaged<SampleHandler>.fromOpaque(ref).takeUnretainedValue()
    handler.pushEncodedSample(sb)
}
