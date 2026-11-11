#!/bin/sh

rm -f /tmp/lower/testfile5
printf '' > /tmp/mntx/test/testfile5
echo hey >> /tmp/mntx/test/testfile5
echo foo >> /tmp/mntx/test2/testfile5
cat /tmp/mntx/test/testfile5
