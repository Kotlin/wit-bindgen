//@ wasmtime-flags = ['-Wcomponent-model-async', '-Wcomponent-model-async-stackful']
package bindings

object IImpl : I {
    override suspend fun readFuture(x: bindings.runtime.FutureReader<kotlin.Unit>) {
        x.read()
    }

    override suspend fun dropFuture(x: bindings.runtime.FutureReader<kotlin.Unit>) {
        x.close()
    }
}
