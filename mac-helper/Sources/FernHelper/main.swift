// Thin bridge to Apple frameworks only. The contract is docs/helper-api.md.
import Foundation

guard let token = ProcessInfo.processInfo.environment["FERN_HELPER_TOKEN"], !token.isEmpty else {
    FileHandle.standardError.write(Data("FERN_HELPER_TOKEN is required\n".utf8))
    exit(2)
}
let server = Server(token: token)
do {
    try server.start { port in
        print("{\"port\":\(port)}")
        fflush(stdout)
    }
} catch {
    FileHandle.standardError.write(Data("cannot listen: \(error)\n".utf8))
    exit(1)
}
// The parent keeps our stdin open; when it exits (or crashes) the pipe closes and so do we.
DispatchQueue.global().async {
    while !FileHandle.standardInput.availableData.isEmpty {}
    exit(0)
}
dispatchMain()
