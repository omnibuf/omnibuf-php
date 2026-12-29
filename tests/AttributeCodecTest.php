<?php

declare(strict_types=1);

namespace OmniBuf\Tests;

use OmniBuf\AttributeCodec;
use OmniBuf\Attributes\OmniBufField;
use OmniBuf\Attributes\OmniBufMessage;
use OmniBuf\Encoder;
use OmniBuf\Exception\DecodeException;
use OmniBuf\Exception\EncodeException;
use OmniBuf\SchemaMeta;
use OmniBuf\WireType;
use PHPUnit\Framework\TestCase;

#[OmniBufMessage('FloatSubnormalMsg')]
final class FloatSubnormalMsg
{
    #[OmniBufField(1, wire: 'float32', omitEmpty: true)]
    public float $f32 = 0.0;
}

#[OmniBufMessage('CyclicAttrNode')]
final class CyclicAttrNode
{
    #[OmniBufField(1, wire: 'uint32')]
    public int $id = 0;

    #[OmniBufField(2, wire: 'message', messageClass: self::class)]
    public ?self $next = null;
}

#[OmniBufMessage('InvalidNumMsg')]
final class InvalidNumMsg
{
    #[OmniBufField(0, wire: 'uint32')]
    public int $bad = 0;
}

#[OmniBufMessage('DupNumMsg')]
final class DupNumMsg
{
    #[OmniBufField(1, wire: 'uint32')]
    public int $a = 0;

    #[OmniBufField(1, wire: 'string')]
    public string $b = '';
}

#[OmniBufMessage('LimitsTargetMsg')]
final class LimitsTargetMsg
{
    #[OmniBufField(1, wire: 'uint32')]
    public int $id = 0;
}

#[OmniBufMessage('SubTargetMsg')]
final class SubTargetMsg
{
    #[OmniBufField(1, wire: 'string')]
    public string $label = '';
}

#[OmniBufMessage('ReentrantHelperMsg')]
final class ReentrantHelperMsg
{
    #[OmniBufField(1, wire: 'uint32')]
    public int $value = 0;
}

final class AttributeCodecTest extends TestCase
{
    public function testOmitsFloat32SubnormalUnderflowingToPositiveZeroWhilePreservingNegativeZero(): void
    {
        $msg = new FloatSubnormalMsg();
        $msg->f32 = 1e-50; // underflows to +0.0 in IEEE 754 float32
        self::assertSame('', AttributeCodec::marshal($msg));

        $msg->f32 = -0.0;
        self::assertNotSame('', AttributeCodec::marshal($msg));
    }

    public function testRejectsCyclicObjectGraphAtMaxNestingDepth(): void
    {
        $a = new CyclicAttrNode();
        $a->id = 1;
        $a->next = $a;

        $this->expectException(EncodeException::class);
        AttributeCodec::marshal($a);
    }

    public function testRejectsOutOfRangeAndDuplicateFieldNumbers(): void
    {
        try {
            AttributeCodec::marshal(new InvalidNumMsg());
            self::fail('Expected EncodeException for field number 0');
        } catch (EncodeException) {
            $this->addToAssertionCount(1);
        }

        $this->expectException(EncodeException::class);
        AttributeCodec::marshal(new DupNumMsg());
    }

    public function testEnforcesCustomMaxDepthOnUnknownFieldsAndField0(): void
    {
        // Build an unknown field #99 containing 3 levels of nested submessages.
        $leaf = new Encoder();
        $leaf->writeUint32Field(1, 7);
        $d3 = $leaf->finish();

        $e2 = new Encoder();
        $e2->writeTag(1, WireType::SUB_MSG);
        $e2->writeRawBytesPayload($d3);
        $d2 = $e2->finish();

        $e1 = new Encoder();
        $e1->writeTag(1, WireType::SUB_MSG);
        $e1->writeRawBytesPayload($d2);
        $d1 = $e1->finish();

        $outer = new Encoder();
        $outer->writeUint32Field(1, 42);
        $outer->writeTag(99, WireType::SUB_MSG);
        $outer->writeRawBytesPayload($d1);
        $packet = $outer->finish();

        // Depth 3 fits in maxDepth=3, fails in maxDepth=2.
        $ok = AttributeCodec::unmarshal($packet, LimitsTargetMsg::class, false, 3, 100);
        self::assertSame(42, $ok->id);

        try {
            AttributeCodec::unmarshal($packet, LimitsTargetMsg::class, false, 2, 100);
            self::fail('Expected DecodeException when unknown submessage exceeds custom maxDepth');
        } catch (DecodeException) {
            $this->addToAssertionCount(1);
        }

        // Field #0 SchemaMeta with a fields map has depth 2 (Field #0 submsg = 1, fields map = 2).
        $meta = new SchemaMeta('LimitsTargetMsg', [1 => 'id']);
        $f0Enc = new Encoder();
        $meta->writeTo($f0Enc);
        $f0Enc->writeUint32Field(1, 99);
        $f0Packet = $f0Enc->finish();

        $okF0 = AttributeCodec::unmarshal($f0Packet, LimitsTargetMsg::class, false, 2, 100);
        self::assertSame(99, $okF0->id);

        $this->expectException(DecodeException::class);
        AttributeCodec::unmarshal($f0Packet, LimitsTargetMsg::class, false, 1, 100);
    }

    public function testEnforcesCustomMaxElementsOnUnknownCollectionsAndField0(): void
    {
        // Unknown field #99 is a WireArray of 5 uint32 elements.
        $enc = new Encoder();
        $enc->writeUint32Field(1, 11);
        $enc->writeTag(99, WireType::ARRAY);
        $enc->beginContainer();
        $enc->writeByte(WireType::UINT);
        $enc->writeVarint(5);
        for ($i = 0; $i < 5; $i++) {
            $enc->writeVarint($i);
        }
        $enc->endContainer();
        $packet = $enc->finish();

        $ok = AttributeCodec::unmarshal($packet, LimitsTargetMsg::class, false, 32, 5);
        self::assertSame(11, $ok->id);

        try {
            AttributeCodec::unmarshal($packet, LimitsTargetMsg::class, false, 32, 4);
            self::fail('Expected DecodeException when unknown WireArray exceeds custom maxElements');
        } catch (DecodeException) {
            $this->addToAssertionCount(1);
        }

        // Field #0 SchemaMeta with 3 field map entries must consume 3 elements from budget.
        $meta = new SchemaMeta('LimitsTargetMsg', [1 => 'id', 2 => 'a', 3 => 'b']);
        $f0Enc = new Encoder();
        $meta->writeTo($f0Enc);
        $f0Enc->writeUint32Field(1, 12);
        $f0Packet = $f0Enc->finish();

        $okF0 = AttributeCodec::unmarshal($f0Packet, LimitsTargetMsg::class, false, 32, 3);
        self::assertSame(12, $okF0->id);

        $this->expectException(DecodeException::class);
        AttributeCodec::unmarshal($f0Packet, LimitsTargetMsg::class, false, 32, 2);
    }

    public function testPropertySetHookReentrancyExceptionAndMismatchedSubMsgMerge(): void
    {
        if (\PHP_VERSION_ID < 80400) {
            $this->markTestSkipped('Property hooks require PHP 8.4+');
        }

        $reentrantClass = 'OmniBuf\\Tests\\HookReentrantMsg_' . bin2hex(random_bytes(4));
        eval(<<<PHP
            namespace OmniBuf\\Tests;
            use OmniBuf\\AttributeCodec;
            use OmniBuf\\Attributes\\OmniBufField;
            use OmniBuf\\Attributes\\OmniBufMessage;

            #[OmniBufMessage('HookReentrantMsg')]
            class {$this->shortClassName($reentrantClass)}
            {
                #[OmniBufField(1, wire: 'string')]
                public string \$trigger = '' {
                    set {
                        \$helper = new ReentrantHelperMsg();
                        \$helper->value = 77;
                        AttributeCodec::marshal(\$helper);
                        \$this->child = new \\stdClass();
                        \$this->trigger = \$value;
                    }
                }

                #[OmniBufField(2, wire: 'message', messageClass: SubTargetMsg::class)]
                public ?object \$child = null;
            }
            PHP);

        $subEnc = new Encoder();
        $subEnc->writeStringField(1, 'hello');
        $enc = new Encoder();
        $enc->writeStringField(1, 'go');
        $enc->writeTag(2, WireType::SUB_MSG);
        $enc->writeRawBytesPayload($subEnc->finish());
        $raw = $enc->finish();

        /** @var class-string $reentrantClass */
        $decoded = AttributeCodec::unmarshal($raw, $reentrantClass);
        /** @var object{trigger: string, child: ?object} $decodedView */
        $decodedView = $decoded;
        self::assertSame('go', $decodedView->trigger);
        self::assertInstanceOf(SubTargetMsg::class, $decodedView->child);
        self::assertSame('hello', $decodedView->child->label);

        $throwingClass = 'OmniBuf\\Tests\\HookThrowingMsg_' . bin2hex(random_bytes(4));
        eval(<<<PHP
            namespace OmniBuf\\Tests;
            use OmniBuf\\Attributes\\OmniBufField;
            use OmniBuf\\Attributes\\OmniBufMessage;

            #[OmniBufMessage('HookThrowingMsg')]
            class {$this->shortClassName($throwingClass)}
            {
                public static int \$secondFieldWrites = 0;

                #[OmniBufField(1, wire: 'string')]
                public string \$first = '' {
                    set {
                        if (\$value === 'boom') {
                            throw new \\RuntimeException('hook boom');
                        }
                        \$this->first = \$value;
                    }
                }

                #[OmniBufField(2, wire: 'uint32')]
                public int \$second = 0 {
                    set {
                        if (\$value !== 0) {
                            self::\$secondFieldWrites++;
                        }
                        \$this->second = \$value;
                    }
                }
            }
            PHP);

        $enc2 = new Encoder();
        $enc2->writeStringField(1, 'boom');
        $enc2->writeUint32Field(2, 123);
        $raw2 = $enc2->finish();

        try {
            /** @var class-string $throwingClass */
            AttributeCodec::unmarshal($raw2, $throwingClass);
            self::fail('Expected RuntimeException from property set hook');
        } catch (\RuntimeException $e) {
            self::assertSame('hook boom', $e->getMessage());
        }
        self::assertSame(0, $throwingClass::$secondFieldWrites);
    }

    private function shortClassName(string $fqcn): string
    {
        $pos = strrpos($fqcn, '\\');
        return $pos === false ? $fqcn : substr($fqcn, $pos + 1);
    }
}
