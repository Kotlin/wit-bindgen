//@ wasmtime-flags = ['-Wcomponent-model-async', '-Wcomponent-model-async-stackful']
package bindings

import bindings.runtime.AsyncSupport

object RunnerRootFunctionsExportsImpl : RunnerRootFunctions.Exports {
    override suspend fun run() {
        var (writer, reader) = createFutureUnit()
        var write = AsyncSupport.async { writer.write(Unit) }
        I.readFuture(reader)
        check(write.await()) { "write failed" }

        val pair = createFutureUnit()
        writer = pair.first
        write = AsyncSupport.async { writer.write(Unit) }
        I.dropFuture(pair.second)
        check(!write.await()) { "write should fail" }
    }
}
