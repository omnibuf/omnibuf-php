<?php

declare(strict_types=1);

namespace OmniBuf\Tests;

use OmniBuf\Encoder;
use OmniBuf\Exception\DecodeException;
use OmniBuf\Opaque;
use OmniBuf\Wire;
use OmniBuf\WireType;
use PHPUnit\Framework\TestCase;

final class OpaqueTest extends TestCase
{
    public function testGetSfixed32MatchesOnlySfixed32WireType(): void
    {
        $enc = new Encoder();
        $enc->writeFixed32Field(1, 999);
        $enc->writeSfixed32Field(2, -123456);
        $buf = $enc->finish();

        // Field 1 is FIXED32, so getSfixed32 must return default 0
        self::assertSame(0, Opaque::getSfixed32($buf, 0, \strlen($buf), 1));
        // Field 2 is SFIXED32, so getSfixed32 must decode -123456
        self::assertSame(-123456, Opaque::getSfixed32($buf, 0, \strlen($buf), 2));
    }

    public function testGetStringArrayEnforcesMaxElements(): void
    {
        $enc = new Encoder();
        $enc->writeTag(1, WireType::ARRAY);
        $enc->beginContainer();
        $enc->writeByte(WireType::STRING);
        $enc->writeVarint(4);
        $enc->writeRawStringPayload('a');
        $enc->writeRawStringPayload('b');
        $enc->writeRawStringPayload('c');
        $enc->writeRawStringPayload('d');
        $enc->endContainer();
        $buf = $enc->finish();

        self::assertSame(['a', 'b', 'c', 'd'], Opaque::getStringArray($buf, 0, \strlen($buf), 1, 4));
        $this->expectException(DecodeException::class);
        Opaque::getStringArray($buf, 0, \strlen($buf), 1, 3);
    }

    public function testGetUint32ArrayEnforcesMaxElements(): void
    {
        $enc = new Encoder();
        $enc->writeTag(1, WireType::ARRAY);
        $enc->beginContainer();
        $enc->writeByte(WireType::UINT);
        $enc->writeVarint(4);
        $enc->writeVarint(1);
        $enc->writeVarint(2);
        $enc->writeVarint(3);
        $enc->writeVarint(4);
        $enc->endContainer();
        $buf = $enc->finish();

        self::assertSame([1, 2, 3, 4], Opaque::getUint32Array($buf, 0, \strlen($buf), 1, 4));
        $this->expectException(DecodeException::class);
        Opaque::getUint32Array($buf, 0, \strlen($buf), 1, 3);
    }

    public function testGetSubMessageSliceRejectsSplitTruncatedSegments(): void
    {
        // Segment 1 declares field #1 WireString with length 5 but only contains 2 bytes ("ab").
        // Segment 2 contains the remaining 3 bytes ("cde") that would look valid if naively concatenated.
        $seg1 = Wire::encodeTag(1, WireType::STRING) . Wire::encodeVarint(5) . 'ab';
        $seg2 = 'cde';

        $enc = new Encoder();
        $enc->writeTag(5, WireType::SUB_MSG);
        $enc->writeRawBytesPayload($seg1);
        $enc->writeTag(5, WireType::SUB_MSG);
        $enc->writeRawBytesPayload($seg2);
        $buf = $enc->finish();

        $this->expectException(DecodeException::class);
        Opaque::getSubMessageSlice($buf, 0, \strlen($buf), 5);
    }

    public function testGetSubMessageSliceMergesValidMultipleSegments(): void
    {
        $e1 = new Encoder();
        $e1->writeUint32Field(1, 10);
        $e2 = new Encoder();
        $e2->writeStringField(2, 'ok');

        $enc = new Encoder();
        $enc->writeTag(5, WireType::SUB_MSG);
        $enc->writeRawBytesPayload($e1->finish());
        $enc->writeTag(5, WireType::SUB_MSG);
        $enc->writeRawBytesPayload($e2->finish());
        $buf = $enc->finish();

        $merged = Opaque::getSubMessageSlice($buf, 0, \strlen($buf), 5);
        self::assertNotNull($merged);
        self::assertSame(10, Opaque::getUint32($merged, 0, \strlen($merged), 1));
        self::assertSame('ok', Opaque::getString($merged, 0, \strlen($merged), 2));
    }
}
