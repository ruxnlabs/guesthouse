/* SPDX-License-Identifier: MIT */
/*
 * Made from NVIDIA's open GPU kernel modules, whose notice follows.
 *
 * Copyright (c) 2021 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
 * associated documentation files (the "Software"), to deal in the Software without restriction,
 * including without limitation the rights to use, copy, modify, merge, publish, distribute,
 * sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in all copies or
 * substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
 * NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
 * NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES
 * OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
 * CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
 */
{ 0x20801301, 8, 0, 4, 8 }, /* NV2080_CTRL_CMD_FB_GET_INFO.fbInfoList (deprecated, hand added) */
{ 0x20801802, 8, 0, 4, 8 }, /* NV2080_CTRL_CMD_BUS_GET_INFO.busInfoList (deprecated, hand added) */
{ 0x20800101, 8, 0, 4, 8 }, /* NV2080_CTRL_CMD_GPU_GET_INFO.gpuInfoList (deprecated, hand added) */
{ 0x00000101, 8, 0, 4, 1 }, /* NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION.pDriverVersionBuffer (deprecated, hand added) */
{ 0x00000101, 16, 0, 4, 1 }, /* NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION.pVersionBuffer (deprecated, hand added) */
{ 0x00000101, 24, 0, 4, 1 }, /* NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION.pTitleBuffer (deprecated, hand added) */
{ 0x00801b01, 8, 0, 4, 1 }, /* NV0080_CTRL_CMD_NVENC_GET_CAPS.capsTbl (deprecated, hand added) */
