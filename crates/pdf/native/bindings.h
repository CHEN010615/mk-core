// Keep the C ABI and spell generated Rust types and fields in Rust style.
#define fpdf_document_t__ DocumentOpaque
#define fpdf_page_t__ PageOpaque
#define fpdf_textpage_t__ TextPageOpaque
#define FPDF_DOCUMENT DocumentHandle
#define FPDF_PAGE PageHandle
#define FPDF_TEXTPAGE TextPageHandle
#define FPDF_BOOL PdfBool
#define FPDF_BYTESTRING PdfByteString
#define _FS_RECTF_ RectFields
#define FS_RECTF NativeRect
#define FPDF_FILEACCESS FileAccess
#define m_FileLen file_len
#define m_GetBlock get_block
#define m_Param context
#define pBuf buffer

#include "fpdfview.h"
#include "fpdf_edit.h"
#include "fpdf_searchex.h"
#include "fpdf_text.h"
#include "fpdf_transformpage.h"
