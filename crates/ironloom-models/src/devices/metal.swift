// Service-owned metadata only: no model, pipeline, command queue or inference operation.
import Foundation
import Metal
import Darwin

struct DeviceReport: Encodable {
    let registry_id: String
    let ordinal: String
    let system_default: Bool
    let has_unified_memory: Bool
}
struct HostMemoryReport: Encodable {
    let total_bytes: String
    let free_bytes: String
}
struct Report: Encodable {
    let devices: [DeviceReport]
    let host_memory: HostMemoryReport?
}
func hostMemory() -> HostMemoryReport? {
    let total = ProcessInfo.processInfo.physicalMemory
    let host = mach_host_self()
    defer { mach_port_deallocate(mach_task_self_, host) }
    var pageSize: vm_size_t = 0
    guard host_page_size(host, &pageSize) == KERN_SUCCESS, pageSize > 0 else { return nil }
    var statistics = vm_statistics64_data_t()
    var count = mach_msg_type_number_t(MemoryLayout<vm_statistics64_data_t>.size / MemoryLayout<integer_t>.size)
    let status = withUnsafeMutablePointer(to: &statistics) { pointer in
        pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
            host_statistics64(host, HOST_VM_INFO64, $0, &count)
        }
    }
    guard status == KERN_SUCCESS,
          count == mach_msg_type_number_t(MemoryLayout<vm_statistics64_data_t>.size / MemoryLayout<integer_t>.size)
    else { return nil }
    // The kernel already includes speculative pages in free_count. Never add them again.
    let (free, overflow) = UInt64(statistics.free_count).multipliedReportingOverflow(by: UInt64(pageSize))
    guard !overflow, total > 0, free <= total else { return nil }
    return HostMemoryReport(total_bytes: String(total), free_bytes: String(free))
}
let defaultRegistry = MTLCreateSystemDefaultDevice()?.registryID
let devices = MTLCopyAllDevices().enumerated().map { index, device in
    let unified: Bool
    if #available(macOS 10.15, *) { unified = device.hasUnifiedMemory }
    else { unified = false }
    return DeviceReport(registry_id: String(device.registryID), ordinal: String(index),
                        system_default: device.registryID == defaultRegistry,
                        has_unified_memory: unified)
}
let report = Report(devices: devices,
                    host_memory: devices.contains(where: { $0.has_unified_memory }) ? hostMemory() : nil)
do {
    FileHandle.standardOutput.write(try JSONEncoder().encode(report))
} catch {
    FileHandle.standardError.write(Data("Device metadata encoding failed\n".utf8))
    exit(1)
}
