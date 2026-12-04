// SPDX-License-Identifier: MIT
//
// air2metallib: an AIR module written as LLVM assembly (helpers/*.ll) into
// a library the device takes, with airconv's own library writer, the one
// it uses for the libraries it makes from DXBC. Built on the Mac against
// the LLVM 15 and airconv built for it; no other compiler is involved.
//
// Usage: air2metallib IN.ll OUT.metallib
//        air2metallib IN.air OUT.metallib FUNCTION
// The second form keeps one entry function of a module that has several
// (DXMT's dxmt_command.metal, compiled by xcrun metal): the device's
// function operation names no function, so a library holds exactly one.

#include "llvm/IR/LLVMContext.h"
#include "llvm/IR/Module.h"
#include "llvm/IR/Constants.h"
#include "llvm/IR/Function.h"
#include "llvm/IR/Metadata.h"
#include <set>
#include <string>
#include "llvm/IR/Verifier.h"
#include "llvm/IRReader/IRReader.h"
#include "llvm/Support/SourceMgr.h"
#include "llvm/Support/raw_ostream.h"
#include "metallib_writer.hpp"

// The entry function named `keep` stays in its air.vertex, air.fragment or
// air.kernel list; every other entry function leaves its list and the
// module, and what only they used goes with them. 1 if `keep` is not an
// entry function of the module.
static int keep_only(llvm::Module &module, const char *keep)
{
	static const char *const lists[] = { "air.vertex", "air.fragment", "air.kernel", "air.object", "air.mesh" };
	std::set<llvm::Function *> others;
	bool found = false;

	for (const char *list : lists) {
		llvm::NamedMDNode *node = module.getNamedMetadata(list);
		std::vector<llvm::MDNode *> kept;

		if (!node)
			continue;
		for (llvm::MDNode *entry : node->operands()) {
			auto *value = llvm::dyn_cast_or_null<llvm::ValueAsMetadata>(entry->getOperand(0).get());
			auto *fn = value ? llvm::dyn_cast<llvm::Function>(value->getValue()) : nullptr;

			if (fn && fn->getName() == keep) {
				kept.push_back(entry);
				found = true;
			} else if (fn) {
				others.insert(fn);
			}
		}
		node->clearOperands();
		for (llvm::MDNode *entry : kept)
			node->addOperand(entry);
	}
	if (!found) {
		llvm::errs() << keep << ": not an entry function of the module\n";
		return 1;
	}
	for (llvm::Function *fn : others) {
		fn->replaceAllUsesWith(llvm::UndefValue::get(fn->getType()));
		fn->eraseFromParent();
	}
	// Functions and globals nothing uses any more, until none is left.
	for (bool erased = true; erased;) {
		erased = false;
		for (auto it = module.begin(); it != module.end();) {
			llvm::Function &fn = *it++;
			if (fn.use_empty() && fn.getName() != keep && !fn.getName().startswith("air.") &&
			    !fn.getName().startswith("llvm.")) {
				fn.eraseFromParent();
				erased = true;
			}
		}
		for (auto it = module.global_begin(); it != module.global_end();) {
			llvm::GlobalVariable &gv = *it++;
			if (gv.use_empty()) {
				gv.eraseFromParent();
				erased = true;
			}
		}
	}
	return 0;
}

int main(int argc, char **argv)
{
	if (argc != 3 && argc != 4) {
		llvm::errs() << "usage: air2metallib IN.ll|IN.air OUT.metallib [FUNCTION]\n";
		return 2;
	}
	llvm::LLVMContext context;
	llvm::SMDiagnostic error;
	std::unique_ptr<llvm::Module> module = llvm::parseIRFile(argv[1], error, context);

	if (!module) {
		error.print(argv[0], llvm::errs());
		return 1;
	}
	if (argc == 4 && keep_only(*module, argv[3]))
		return 1;
	if (llvm::verifyModule(*module, &llvm::errs()))
		return 1;
	std::error_code code;
	llvm::raw_fd_ostream out(argv[2], code);
	if (code) {
		llvm::errs() << argv[2] << ": " << code.message() << "\n";
		return 1;
	}
	dxmt::metallib::MetallibWriter writer;
	writer.Write(*module, out);
	return 0;
}
