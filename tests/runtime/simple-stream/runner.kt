//@ wasmtime-flags = ['-Wcomponent-model-async', '-Wcomponent-model-async-stackful']
package bindings

import bindings.runtime.AsyncSupport

object RunnerRootFunctionsExportsImpl : RunnerRootFunctions.Exports {
    override suspend fun run() {
        val (tx, rx) = createStreamUnit()
        val test = AsyncSupport.async {
            check(tx.write(listOf(Unit)) == 1)
            check(tx.write(listOf(Unit, Unit)) == 2)
            check(tx.write(listOf(Unit, Unit)) == -1) { "write should observe drop" }
        }
        I.readStream(rx)
        test.await()
    }
}
