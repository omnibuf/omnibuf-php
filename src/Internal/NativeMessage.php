<?php

declare(strict_types=1);

namespace OmniBuf\Internal;

use OmniBuf\Encoder;
use OmniBuf\GeneratedMessage;

if (!\class_exists(NativeMessage::class, false)) {
    /**
     * Pure-PHP fallback base class for generated OmniBuf messages.
     *
     * When `ext-omnibuf` is loaded, the native extension registers
     * `OmniBuf\Internal\NativeMessage` directly at MINIT so this file is not
     * autoloaded.
     */
    abstract class NativeMessage implements GeneratedMessage
    {
        public function marshalOmnibuf(bool $deterministic = false, bool $selfDescribing = false): string
        {
            $enc = new Encoder();
            if ($selfDescribing) {
                static::schemaMeta()->writeTo($enc, true);
            }
            $this->marshalTo($enc, $deterministic);
            return $enc->finish();
        }
    }
}
