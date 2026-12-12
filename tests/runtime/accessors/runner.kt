//@ wasmtime-flags = '-Wcomponent-model-accessors'
package bindings

import bindings.runtime.ComponentException

private fun errorOf(r: Result<Unit>): String? = (r.exceptionOrNull() as ComponentException?)?.value as String?

object RunnerRootFunctionsExportsImpl : RunnerRootFunctions.Exports {
    override fun run() {
        check(I.getCounter() == 0u)
        I.setCounter(5u)
        check(I.getCounter() == 5u)
        I.setCounter(UInt.MAX_VALUE)
        check(I.getCounter() == UInt.MAX_VALUE)

        check(I.getReadOnly() == "read only")

        check(I.getBounded() == 0u)
        check(I.setBounded(10u).isSuccess)
        check(I.getBounded() == 10u)
        check(errorOf(I.setBounded(101u)) == "101 is out of bounds")
        check(I.getBounded() == 10u)

        val a = I.Blob(listOf(1u, 2u, 3u))
        val b = I.Blob(listOf(4u, 5u))
        check(a.contents() == listOf<UByte>(1u, 2u, 3u))
        check(a.getPosition() == 0uL)
        check(b.getPosition() == 0uL)
        a.setPosition(2uL)
        check(a.getPosition() == 2uL)
        check(b.getPosition() == 0uL)
        b.setPosition(1uL)
        check(a.getPosition() == 2uL)
        check(b.getPosition() == 1uL)

        check(a.getLabel() == "")
        check(a.setLabel("hello").isSuccess)
        check(a.getLabel() == "hello")
        check(b.getLabel() == "")
        check(errorOf(a.setLabel("")) == "label must not be empty")
        check(a.getLabel() == "hello")

        check(I.Blob.getMaxSize() == 1024uL)
        check(I.Blob.setMaxSize(2048uL).isSuccess)
        check(I.Blob.getMaxSize() == 2048uL)
        check(errorOf(I.Blob.setMaxSize(0uL)) == "max size must be nonzero")
        check(I.Blob.getMaxSize() == 2048uL)
    }
}
