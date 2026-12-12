//@ wasmtime-flags = ['-Wcomponent-model-async', '-Wcomponent-model-async-stackful']
package bindings

object IImpl : I {
    override suspend fun readStream(x: bindings.runtime.StreamReader<kotlin.Unit>) {
        check(x.read(1)!!.size == 1)
        check(x.read(2)!!.size == 2)
        x.close()
    }
}
