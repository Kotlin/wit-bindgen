//@ wasmtime-flags = '-Wcomponent-model-accessors'
package bindings

import bindings.runtime.ComponentException

object IImpl : I {
    private var counter = 0u
    private var bounded = 0u

    class BlobImpl : I.Blob {
        private val contents: List<UByte>
        private var position = 0uL
        private var label = ""

        constructor(init: List<UByte>) {
            contents = init
        }

        override fun contents(): List<UByte> = contents
        override fun getPosition(): ULong = position
        override fun setPosition(value: ULong) {
            position = value
        }
        override fun getLabel(): String = label
        override fun setLabel(value: String): Result<Unit> {
            if (value.isEmpty()) return Result.failure(ComponentException("label must not be empty"))
            label = value
            return Result.success(Unit)
        }

        companion object : Statics {
            private var maxSize = 1024uL

            override fun getMaxSize(): ULong = maxSize
            override fun setMaxSize(value: ULong): Result<Unit> {
                if (value == 0uL) return Result.failure(ComponentException("max size must be nonzero"))
                maxSize = value
                return Result.success(Unit)
            }
        }
    }

    override fun getCounter(): UInt = counter
    override fun setCounter(value: UInt) {
        counter = value
    }
    override fun getReadOnly(): String = "read only"
    override fun getBounded(): UInt = bounded
    override fun setBounded(value: UInt): Result<Unit> {
        if (value > 100u) return Result.failure(ComponentException("$value is out of bounds"))
        bounded = value
        return Result.success(Unit)
    }
}
