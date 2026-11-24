/* SPDX-License-Identifier: GPL-2.0-only */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/loop.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHUNK (128 * 1024)
#define LOOP "/dev/loop0"
#define ROOT "/mnt"

static void check(int ok, const char *what)
{
	if (!ok) {
		fprintf(stderr, "FAIL: %s (errno %d: %s)\n", what, errno, strerror(errno));
		exit(1);
	}
}

static int open_file(const char *path)
{
	int fd = open(path, O_RDONLY | O_CLOEXEC);

	check(fd >= 0, path);
	return fd;
}

static void load(const char *path, const char *args)
{
	int fd = open_file(path);

	check(syscall(SYS_finit_module, fd, args, 0) == 0, path);
	close(fd);
}

static int attach(const char *image, int writable)
{
	char path[128];
	struct loop_config config = { .info.lo_flags = writable ? 0 : LO_FLAGS_READ_ONLY };
	int flags = writable ? O_RDWR : O_RDONLY;
	int loop = open(LOOP, flags | O_CLOEXEC);
	int fd;

	snprintf(path, sizeof(path), "/fixtures/%s", image);
	check(loop >= 0, "open loop");
	fd = open(path, flags | O_CLOEXEC);
	check(fd >= 0, path);
	config.fd = fd;
	check(ioctl(loop, LOOP_CONFIGURE, &config) == 0, image);
	close(fd);
	return loop;
}

static void detach(int loop)
{
	check(ioctl(loop, LOOP_CLR_FD, 0) == 0, "detach loop");
	close(loop);
}

static void reject_mount(const char *name, unsigned long flags, int error)
{
	int loop = attach(name, 0);

	check(mount(LOOP, ROOT, "compressfs", flags, NULL) < 0 && errno == error, name);
	detach(loop);
}

static void reject_read(const char *name, off_t offset, off_t intact)
{
	int loop = attach(name, 0);
	char buf, expected;
	int fd, source;

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, name);
	fd = open_file(ROOT "/sample");
	source = open_file("/fixtures/expected");
	check(pread(source, &expected, 1, intact) == 1, "intact fixture offset");
	close(source);
	check(pread(fd, &buf, 1, offset) == -1 && errno == EIO, name);
	check(pread(fd, &buf, 1, intact) == 1 && buf == expected, "intact chunk after EIO");
	check(pread(fd, &buf, 1, offset) == -1 && errno == EIO, "retry corrupt chunk");
	close(fd);
	check(umount(ROOT) == 0, name);
	detach(loop);
}

static void list(const char *path, unsigned int wanted)
{
	DIR *dir = opendir(path);
	struct dirent *entry;
	unsigned int seen = 0;

	check(dir != NULL, path);
	errno = 0;
	while ((entry = readdir(dir))) {
		unsigned int bit;

		if (!strcmp(entry->d_name, "."))
			bit = 1;
		else if (!strcmp(entry->d_name, ".."))
			bit = 2;
		else if (!strcmp(entry->d_name, "empty") && entry->d_type == DT_REG)
			bit = 4;
		else if (!strcmp(entry->d_name, "empty-dir") && entry->d_type == DT_DIR)
			bit = 8;
		else if (!strcmp(entry->d_name, "sample") && entry->d_type == DT_REG)
			bit = 16;
		else
			bit = 0;
		check(bit && !(seen & bit), "unexpected directory entry");
		seen |= bit;
	}
	check(errno == 0 && seen == wanted, path);
	closedir(dir);
}

static void check_window(int fd, const unsigned char *expected, size_t size,
			 size_t offset, size_t count)
{
	unsigned char data[8192];
	size_t actual = offset >= size ? 0 : size - offset;

	if (actual > count)
		actual = count;
	check(count <= sizeof(data), "pread test buffer");
	check(pread(fd, data, count, offset) == (ssize_t)actual, "pread length");
	check(!actual || memcmp(data, expected + offset, actual) == 0, "pread data");
}

static void random_reads(const char *path, const unsigned char *expected,
			 size_t size, uint32_t seed)
{
	int fd = open_file(path);

	check_window(fd, expected, size, CHUNK - 21, 8192);
	check_window(fd, expected, size, CHUNK * 2 - 1, 4097);
	check_window(fd, expected, size, size - 4, 512);
	check_window(fd, expected, size, size + 1, 512);
	for (int i = 0; i < 128; i++) {
		seed = seed * 1664525u + 1013904223u;
		check_window(fd, expected, size, seed % (size + 1), 3073);
	}
	close(fd);
}

static void concurrent_reads(const unsigned char *expected, size_t size,
			     const unsigned char *other)
{
	pid_t readers[4];

	for (size_t i = 0; i < sizeof(readers) / sizeof(readers[0]); i++) {
		readers[i] = fork();
		check(readers[i] >= 0, "fork");
		if (!readers[i]) {
			if (other && i % 2)
				random_reads(ROOT "/other", other, size, i + 1);
			else
				random_reads(ROOT "/sample", expected, size, i + 1);
			_exit(0);
		}
	}
	for (size_t i = 0; i < sizeof(readers) / sizeof(readers[0]); i++) {
		int status;

		check(waitpid(readers[i], &status, 0) == readers[i] &&
		      WIFEXITED(status) && WEXITSTATUS(status) == 0, "concurrent reads");
	}
}

static void verify_sample(const unsigned char *expected, size_t size, unsigned int crc)
{
	int fd = open_file(ROOT "/sample");
	struct stat st;
	unsigned char buf[8192];
	ssize_t n;
	size_t pos = 0;
	uint32_t calculated = UINT32_MAX;
	const unsigned char *map;
	size_t page_size = sysconf(_SC_PAGESIZE);
	size_t mapped_size = (size + page_size - 1) / page_size * page_size;

	check(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) &&
	      st.st_size == (off_t)size && (st.st_mode & 0777) == 0444 &&
	      st.st_uid == 0 && st.st_gid == 0 && st.st_mtime == 0 && st.st_nlink == 1 &&
	      st.st_blocks > 0 && st.st_blocks * 512 < (off_t)size, "file metadata");
	while ((n = read(fd, buf, sizeof(buf))) > 0) {
		check((size_t)n <= size - pos && memcmp(expected + pos, buf, n) == 0,
		      "sequential read data");
		for (ssize_t i = 0; i < n; i++) {
			calculated ^= buf[i];
			for (int bit = 0; bit < 8; bit++)
				calculated = (calculated >> 1) ^ (0xedb88320u & -(calculated & 1));
		}
		pos += n;
	}
	check(n == 0 && pos == size && ~calculated == crc, "sequential length and CRC32");
	map = mmap(NULL, mapped_size, PROT_READ, MAP_PRIVATE, fd, 0);
	check(map != MAP_FAILED && !memcmp(map, expected, size), "read-only mmap");
	for (size_t i = size; i < mapped_size; i++)
		check(map[i] == 0, "zero-filled EOF tail");
	check(munmap((void *)map, mapped_size) == 0, "munmap");
	close(fd);
}

static void verify_empty(void)
{
	struct statfs fs;
	struct stat st;
	char byte;
	int fd = open_file(ROOT "/empty");

	check(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 0, "empty file stat");
	check(read(fd, &byte, 1) == 0, "empty file read");
	close(fd);
	check(statfs(ROOT, &fs) == 0 && fs.f_bsize == 4096 && fs.f_blocks > 1 &&
	      fs.f_files == 4 && fs.f_bfree == 0 && fs.f_namelen == 63, "statfs");
	list(ROOT "/empty-dir", 3);
	check(stat(ROOT, &st) == 0 && S_ISDIR(st.st_mode) && st.st_nlink == 3, "root metadata");
	check(stat(ROOT "/empty-dir", &st) == 0 && S_ISDIR(st.st_mode) &&
	      st.st_nlink == 2, "empty directory metadata");
	check(stat(ROOT "/empty-dir/missing", &st) < 0 && errno == ENOENT, "empty child lookup");
	check(stat(ROOT "/missing", &st) < 0 && errno == ENOENT, "negative root lookup");
	check(open(ROOT "/sample", O_WRONLY) < 0 && errno == EROFS, "write rejection");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, NULL) < 0 && errno == EROFS,
	      "read-write remount rejection");
}

static void verify_multiple_files(const unsigned char *sample, size_t size)
{
	struct stat source, a, b;
	int fd = open_file("/fixtures/expected-other");
	const unsigned char *other;
	int loop;

	check(fstat(fd, &source) == 0 && source.st_size == (off_t)size, "second fixture size");
	other = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
	check(other != MAP_FAILED, "second fixture mmap");
	close(fd);

	loop = attach("multi-file", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "two-file mount");
	check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) < 0 && errno == EWOULDBLOCK,
	      "mounted filesystem pins its module");
	check(stat(ROOT "/sample", &a) == 0 && stat(ROOT "/other", &b) == 0 &&
	      a.st_ino != b.st_ino && a.st_size == b.st_size, "distinct inodes");
	concurrent_reads(sample, size, other);
	check(umount(ROOT) == 0, "two-file unmount");
	detach(loop);
	check(munmap((void *)other, size) == 0, "unmap second fixture");
}

static void verify_v2(const char *name, const char *fixture)
{
	int loop = attach(name, 0);
	int source = open_file(fixture);
	struct stat st, source_st;
	const unsigned char *expected;
	size_t size;
	int fd;

	check(fstat(source, &source_st) == 0 && source_st.st_size > CHUNK * 2,
	      "v2 fixture size");
	size = source_st.st_size;
	expected = mmap(NULL, size, PROT_READ, MAP_PRIVATE, source, 0);
	check(expected != MAP_FAILED, "v2 fixture mmap");
	close(source);

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, name);
	list(ROOT, 23);
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &st) == 0 && st.st_size == source_st.st_size &&
	      st.st_mtime > 0 && st.st_blocks == 16, "v2 file metadata");
	for (size_t offset = 0; offset < size; offset += 4093)
		check_window(fd, expected, size, offset, 4099);
	check_window(fd, expected, size, CHUNK - 11, 41);
	check_window(fd, expected, size, 2 * CHUNK - 11, 150);
	close(fd);

	fd = open_file(ROOT "/empty");
	check(fstat(fd, &st) == 0 && st.st_size == 0, "v2 empty inode");
	close(fd);
	check(umount(ROOT) == 0, "v2 unmount");
	detach(loop);
	check(munmap((void *)expected, size) == 0, "v2 fixture munmap");
}

static void verify_v2_faults(void)
{
	int loop = attach("v2-bad-payload", 0);
	int fd;
	char byte;

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "v2 corrupt payload mount");
	fd = open_file(ROOT "/sample");
	check(pread(fd, &byte, 1, 0) < 0 && errno == EIO, "v2 corrupt payload read");
	check(pread(fd, &byte, 1, 2 * CHUNK + 17) == 1 && byte == 't', "v2 intact extent");
	close(fd);
	check(umount(ROOT) == 0, "v2 corrupt payload unmount");
	detach(loop);
	reject_mount("v2", 0, EROFS);
	reject_mount("v2-no-valid-root", MS_RDONLY, EUCLEAN);
	reject_mount("v2-conflicting-uuid", MS_RDONLY, EUCLEAN);
	reject_mount("v2-overlapping-roots", MS_RDONLY, EUCLEAN);
}

static void run(void)
{
	struct stat st;
	unsigned int crc;
	const unsigned char *expected;
	FILE *crc_file;
	size_t size;
	int fd, loop;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "mount devtmpfs");
	load("/loop.ko", "max_loop=1");
	load("/compressfs.ko", "");
	puts("VM: modules loaded");
	reject_mount("valid", 0, EROFS);
	reject_mount("bad-magic", MS_RDONLY, EUCLEAN);
	reject_mount("bad-table-crc", MS_RDONLY, EUCLEAN);
	reject_mount("bad-version", MS_RDONLY, EUCLEAN);
	reject_mount("bad-algorithm", MS_RDONLY, EUCLEAN);
	reject_mount("bad-entry-count", MS_RDONLY, EUCLEAN);
	reject_mount("bad-reserved", MS_RDONLY, EUCLEAN);
	reject_mount("duplicate-name", MS_RDONLY, EUCLEAN);
	reject_mount("overlapping-extents", MS_RDONLY, EUCLEAN);
	reject_mount("bad-extent-offset", MS_RDONLY, EUCLEAN);
	reject_mount("bad-size", MS_RDONLY, EUCLEAN);
	reject_mount("short-device", MS_RDONLY, EUCLEAN);
	reject_read("bad-payload-crc", 0, CHUNK);
	reject_read("bad-frame", 0, CHUNK);
	reject_read("short-frame", CHUNK * 2, 0);
	puts("VM: corrupt metadata, device truncation and invalid frames rejected");

	loop = attach("empty-root", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "empty root mount");
	list(ROOT, 3);
	check(umount(ROOT) == 0, "empty root unmount");
	detach(loop);

	fd = open_file("/fixtures/expected");
	check(fstat(fd, &st) == 0 && st.st_size > CHUNK * 2, "fixture size");
	size = st.st_size;
	expected = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
	check(expected != MAP_FAILED, "fixture mmap");
	close(fd);
	crc_file = fopen("/fixtures/expected.crc", "r");
	check(crc_file && fscanf(crc_file, "%x", &crc) == 1, "fixture CRC32");
	fclose(crc_file);

	loop = attach("valid", 1);
	for (int i = 0; i < 5; i++) {
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "valid mount");
		list(ROOT, 31);
		verify_empty();
		concurrent_reads(expected, size, NULL);
		verify_sample(expected, size, crc);
		check(umount(ROOT) == 0, "valid unmount");
	}
	detach(loop);
	verify_multiple_files(expected, size);
	verify_v2("v2", "/fixtures/v2-expected");
	verify_v2("v2-bad-latest-snapshot", "/fixtures/v2-fallback-expected");
	verify_v2("v2-bad-slot-zero", "/fixtures/v2-slot-one-expected");
	verify_v2_faults();
	puts("VM: v2 raw, Zstd, sparse and clipped reads, checkpoint fallback and errors verified");
	munmap((void *)expected, size);
	check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) == 0, "module unload");
	check(syscall(SYS_delete_module, "loop", O_NONBLOCK) == 0, "loop unload");
	puts("VM: five mount cycles, concurrent/boundary reads, sequential CRC32, mmap and empty entries verified");
	puts("VM: concurrent reads across two files and module pinning verified");
}

int main(void)
{
	int status;
	pid_t child;

	setvbuf(stdout, NULL, _IONBF, 0);
	child = fork();
	check(child >= 0, "fork guest tests");
	if (!child) {
		run();
		_exit(0);
	}
	if (waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status))
		puts("COMPRESSFS_VM_PASS");
	else
		puts("COMPRESSFS_VM_FAIL");
	sync();
	reboot(RB_POWER_OFF);
	return 1;
}
